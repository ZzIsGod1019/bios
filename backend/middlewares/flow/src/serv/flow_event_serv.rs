use std::{collections::HashMap, str::FromStr};

use async_recursion::async_recursion;
use bios_basic::rbum::dto::rbum_filer_dto::RbumBasicFilterReq;
use rust_decimal::{prelude::FromPrimitive, Decimal};
use serde_json::{json, Value};
use tardis::{
    basic::{dto::TardisContext, result::TardisResult},
    chrono::{Local, SecondsFormat, Utc},
    db::sea_orm::{
        self,
        sea_query::{Expr, Query},
    },
    log::{debug, warn},
    TardisFunsInst,
};

use crate::{
    domain::flow_inst,
    dto::{
        flow_cond_dto::BasicQueryCondInfo,
        flow_external_dto::{FlowExternalCallbackOp, FlowExternalParams},
        flow_inst_dto::{FlowInstDetailResp, FlowInstFilterReq, FlowInstTransferReq},
        flow_model_dto::{FlowModelDetailResp, FlowModelFilterReq},
        flow_model_version_dto::FlowModelVersionFilterReq,
        flow_state_dto::FlowStateFilterReq,
        flow_transition_dto::{
            FlowTransitionActionByStateChangeInfo, FlowTransitionActionByVarChangeInfo, FlowTransitionActionByVarChangeInfoChangedKind, FlowTransitionActionChangeAgg,
            FlowTransitionActionChangeKind, FlowTransitionFrontActionInfo, FlowTransitionFrontActionRightValue, FlowTransitionPostActionInfo, StateChangeConditionOp, TagRelKind,
        },
    },
    helper::loop_check_helper,
};

use super::{
    flow_external_serv::FlowExternalServ,
    flow_inst_serv::FlowInstServ,
    flow_log_serv::{FlowLogServ, PostActionChildStateChangeInfo},
    flow_model_serv::FlowModelServ,
    flow_model_version_serv::FlowModelVersionServ,
    flow_state_serv::FlowStateServ,
};
use bios_basic::rbum::serv::rbum_item_serv::RbumItemCrudOperation;

use itertools::Itertools;

/// 后置动作解析后的作用目标。
struct PostActionTarget {
    /// 关联对象 tag。为 None 时表示作用于当前实例自身。
    rel_tag: Option<String>,
    /// 关联数据项的业务对象 ID。
    rel_bus_obj_ids: Vec<String>,
}

impl PostActionTarget {
    /// 指向关联对象、但实例没有关联数据项（未配置关联关系）。
    fn rel_obj_missing(&self) -> bool {
        self.rel_tag.is_some() && self.rel_bus_obj_ids.is_empty()
    }
}

pub struct FlowEventServ;

impl FlowEventServ {
    #[async_recursion]
    pub async fn do_front_change(
        flow_inst_detail: &FlowInstDetailResp,
        modified_instance_transations: loop_check_helper::InstancesTransition,
        ctx: &TardisContext,
        funs: &TardisFunsInst,
    ) -> TardisResult<()> {
        if !flow_inst_detail.main {
            return Ok(());
        }
        let flow_version = FlowModelVersionServ::get_item(
            &flow_inst_detail.rel_flow_version_id,
            &FlowModelVersionFilterReq {
                basic: RbumBasicFilterReq {
                    with_sub_own_paths: true,
                    own_paths: Some("".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
            funs,
            ctx,
        )
        .await?;
        let flow_transitions = flow_version
            .states()
            .into_iter()
            .find(|state| state.id == flow_inst_detail.current_state_id)
            .ok_or_else(|| funs.err().not_found("flow_event", "do_front_change", "illegal response", "404-flow-transition-not-found"))?
            .transitions;
        if flow_transitions.is_empty() {
            return Ok(());
        }
        for flow_transition in flow_transitions {
            if Self::check_front_conditions(flow_inst_detail, flow_transition.action_by_front_changes())? {
                FlowInstServ::transfer(
                    flow_inst_detail,
                    &FlowInstTransferReq {
                        flow_transition_id: flow_transition.id.clone(),
                        message: None,
                        vars: None,
                    },
                    true,
                    FlowExternalCallbackOp::ConditionalTrigger,
                    None,
                    modified_instance_transations.clone(),
                    ctx,
                    funs,
                )
                .await?;
                break;
            }
        }

        Ok(())
    }

    fn check_front_conditions(flow_inst_detail: &FlowInstDetailResp, conditions: Vec<FlowTransitionFrontActionInfo>) -> TardisResult<bool> {
        if flow_inst_detail.current_vars.is_none() || conditions.is_empty() {
            return Ok(false);
        }
        let current_vars = flow_inst_detail.current_vars.clone().unwrap_or_default();
        for condition in conditions {
            if !Self::do_check_front_condition(&current_vars, &condition)? {
                return Ok(false);
            }
        }

        Ok(true)
    }

    fn do_check_front_condition(current_vars: &HashMap<String, Value>, condition: &FlowTransitionFrontActionInfo) -> TardisResult<bool> {
        match condition.right_value {
            FlowTransitionFrontActionRightValue::ChangeContent => {
                let left_value = if let Some(custom_value) = current_vars.get(&format!("custom_{}", condition.left_value)) {
                    Some(custom_value)
                } else {
                    current_vars.get(&condition.left_value)
                };
                if let Some(left_value) = left_value {
                    Ok(condition.relevance_relation.check_conform(
                        left_value.as_str().unwrap_or(left_value.to_string().as_str()).to_string(),
                        condition
                            .change_content
                            .clone()
                            .unwrap_or_default()
                            .as_str()
                            .unwrap_or(condition.change_content.clone().unwrap_or_default().to_string().as_str())
                            .to_string(),
                    ))
                } else {
                    Ok(false)
                }
            }
            FlowTransitionFrontActionRightValue::SelectField => {
                if let (Some(left_value), Some(right_value)) = (
                    current_vars.get(&condition.left_value),
                    current_vars.get(&condition.select_field.clone().unwrap_or_default()),
                ) {
                    Ok(condition.relevance_relation.check_conform(
                        left_value.as_str().unwrap_or(left_value.to_string().as_str()).to_string(),
                        right_value.as_str().unwrap_or(left_value.to_string().as_str()).to_string(),
                    ))
                } else {
                    Ok(false)
                }
            }
            FlowTransitionFrontActionRightValue::RealTime => {
                if let Some(left_value) = current_vars.get(&condition.left_value) {
                    Ok(condition.relevance_relation.check_conform(
                        left_value.as_str().unwrap_or(left_value.to_string().as_str()).to_string(),
                        Local::now().to_rfc3339_opts(SecondsFormat::Millis, true),
                    ))
                } else {
                    Ok(false)
                }
            }
            FlowTransitionFrontActionRightValue::None => {
                if let Some(left_value) = current_vars.get(&condition.left_value) {
                    Ok(condition.relevance_relation.check_conform(left_value.as_str().unwrap_or(left_value.to_string().as_str()).to_string(), "".to_string()))
                } else {
                    Ok(false)
                }
            }
        }
    }

    pub async fn do_post_change(
        flow_inst_detail: &FlowInstDetailResp,
        flow_transition_id: &str,
        modified_instance_transations: loop_check_helper::InstancesTransition,
        ctx: &TardisContext,
        funs: &TardisFunsInst,
    ) -> TardisResult<()> {
        if !flow_inst_detail.main {
            return Ok(());
        }
        let global_ctx = TardisContext {
            own_paths: "".to_string(),
            ..ctx.clone()
        };
        let flow_version = FlowModelVersionServ::get_item(
            &flow_inst_detail.rel_flow_version_id,
            &FlowModelVersionFilterReq {
                basic: RbumBasicFilterReq {
                    with_sub_own_paths: true,
                    own_paths: Some("".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
            funs,
            ctx,
        )
        .await?;
        let flow_model = FlowModelServ::get_item(
            &flow_version.rel_model_id,
            &FlowModelFilterReq {
                basic: RbumBasicFilterReq {
                    with_sub_own_paths: true,
                    own_paths: Some("".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
            funs,
            ctx,
        )
        .await?;
        let model_transition = flow_version
            .states()
            .into_iter()
            .find(|state| state.id == flow_inst_detail.current_state_id)
            .ok_or_else(|| funs.err().not_found("flow_event", "do_front_change", "illegal response", "404-flow-transition-not-found"))?
            .transitions;
        let next_flow_transition = model_transition
            .iter()
            .find(|trans| trans.id == flow_transition_id)
            .ok_or_else(|| funs.err().not_found("flow_inst", "transfer", "no transferable state", "404-flow-inst-transfer-state-not-found"))?;
        let new_inst = FlowInstServ::get(&flow_inst_detail.id, funs, ctx).await?;
        let prev_flow_state = FlowStateServ::get_item(
            &next_flow_transition.from_flow_state_id,
            &FlowStateFilterReq {
                basic: RbumBasicFilterReq {
                    with_sub_own_paths: true,
                    ..Default::default()
                },
                ..Default::default()
            },
            funs,
            &global_ctx,
        )
        .await?;
        let next_flow_state = FlowStateServ::get_item(
            &new_inst.current_state_id,
            &FlowStateFilterReq {
                basic: RbumBasicFilterReq {
                    with_sub_own_paths: true,
                    ..Default::default()
                },
                ..Default::default()
            },
            funs,
            &global_ctx,
        )
        .await?;

        let post_changes = next_flow_transition.action_by_post_changes();
        if post_changes.is_empty() {
            return Ok(());
        }

        // merge modify field
        let mut modify_self_field_params = vec![];

        for post_change in post_changes {
            // 先解析后置动作的作用目标：未配置关联关系的实例不存在关联数据项，
            // 动作本身无从生效，不应记为「当前实例字段条件不满足」。
            let target = Self::resolve_post_action_target(&flow_model, &new_inst, &post_change, funs, ctx).await?;
            if target.rel_obj_missing() {
                debug!(
                    "skip post action, rel obj not found, inst_id: {}, describe: {}, rel_tag: {:?}",
                    new_inst.id, post_change.describe, target.rel_tag
                );
                continue;
            }
            if !Self::check_post_action_current_vars(&post_change, &new_inst) {
                warn!("skip post action, current_vars not match, inst_id: {}, describe: {}", new_inst.id, post_change.describe);
                let action_kind_text = match &post_change.kind {
                    FlowTransitionActionChangeKind::State => "状态",
                    FlowTransitionActionChangeKind::Var => "字段",
                };
                if let Err(e) = FlowLogServ::add_post_action_not_effective_log(&new_inst, action_kind_text, &post_change.describe, false, funs, ctx).await {
                    warn!(
                        "add post action not effective log failed, inst_id: {}, describe: {}, error: {:?}",
                        new_inst.id, post_change.describe, e
                    );
                }
                continue;
            }
            let post_change = FlowTransitionActionChangeAgg::from(post_change);
            match post_change.kind {
                FlowTransitionActionChangeKind::Var => {
                    if let Some(change_info) = post_change.var_change_info {
                        if let Some(rel_tag) = target.rel_tag.clone() {
                            for rel_bus_obj_id in target.rel_bus_obj_ids.clone() {
                                let inst_id = FlowInstServ::get_inst_ids_by_rel_business_obj_id(vec![rel_bus_obj_id.clone()], true, funs, ctx).await?.pop().unwrap_or_default();
                                let child_inst_detail = FlowInstServ::get(&inst_id, funs, ctx).await?;
                                let var_change_info = Self::prepare_var_change_info(&child_inst_detail, &change_info, funs, ctx).await?;
                                FlowExternalServ::do_modify_field(
                                    &rel_tag,
                                    Some(next_flow_transition.clone()),
                                    &rel_bus_obj_id,
                                    &inst_id,
                                    Some(FlowExternalCallbackOp::PostAction),
                                    Some(false),
                                    None,
                                    child_inst_detail.current_state_name.clone(),
                                    child_inst_detail.current_state_color.clone(),
                                    child_inst_detail.current_state_sys_kind.clone(),
                                    child_inst_detail.current_state_name.clone(),
                                    child_inst_detail.current_state_sys_kind.clone(),
                                    vec![FlowExternalParams {
                                        rel_kind: None,
                                        rel_tag: None,
                                        var_id: None,
                                        var_name: Some(var_change_info.var_name.clone()),
                                        value: var_change_info.changed_val.clone(),
                                        changed_kind: var_change_info.changed_kind.clone(),
                                        guard_conf: None,
                                    }],
                                    Some(flow_inst_detail.rel_business_obj_id.clone()),
                                    ctx,
                                    funs,
                                )
                                .await?;
                                let rel_flow_inst = FlowInstServ::get(&inst_id, funs, ctx).await?;
                                FlowEventServ::do_front_change(&rel_flow_inst, modified_instance_transations.clone(), ctx, funs).await?;
                            }
                        } else {
                            let var_change_info = Self::prepare_var_change_info(flow_inst_detail, &change_info, funs, ctx).await?;
                            modify_self_field_params.push(FlowExternalParams {
                                rel_kind: None,
                                rel_tag: None,
                                var_id: None,
                                var_name: Some(var_change_info.var_name.clone()),
                                value: var_change_info.changed_val.clone(),
                                changed_kind: var_change_info.changed_kind,
                                guard_conf: None,
                            });
                        }
                    }
                }
                FlowTransitionActionChangeKind::State => {
                    if let Some(change_info) = post_change.state_change_info {
                        let inst_ids = Self::find_inst_ids_by_rel_obj_ids(&flow_model, target.rel_bus_obj_ids, &change_info, funs, ctx).await?;
                        Self::do_modify_state_by_post_action(flow_inst_detail, inst_ids, &change_info, modified_instance_transations.clone(), funs, ctx).await?;
                    }
                }
            }
        }

        if !modify_self_field_params.is_empty() {
            FlowExternalServ::do_modify_field(
                &flow_model.tag,
                Some(next_flow_transition.clone()),
                &flow_inst_detail.rel_business_obj_id,
                &flow_inst_detail.id,
                Some(FlowExternalCallbackOp::PostAction),
                Some(false),
                None,
                Some(next_flow_state.name.clone()),
                Some(next_flow_state.color.clone()),
                Some(next_flow_state.sys_state.clone()),
                Some(prev_flow_state.name.clone()),
                Some(prev_flow_state.sys_state.clone()),
                modify_self_field_params,
                Some(flow_inst_detail.rel_business_obj_id.clone()),
                ctx,
                funs,
            )
            .await?;
            FlowEventServ::do_front_change(flow_inst_detail, modified_instance_transations.clone(), ctx, funs).await?;
        }

        Ok(())
    }

    /// 解析后置动作的作用目标，用于在执行前判断关联数据项是否存在。
    /// 作用于当前实例自身的动作直接返回空目标；指向关联对象的动作会查询关联数据项，
    /// 未配置关联关系时依赖返回的 rel_bus_obj_ids 为空来判断。
    async fn resolve_post_action_target(
        flow_model: &FlowModelDetailResp,
        flow_inst_detail: &FlowInstDetailResp,
        post_change: &FlowTransitionPostActionInfo,
        funs: &TardisFunsInst,
        ctx: &TardisContext,
    ) -> TardisResult<PostActionTarget> {
        let rel_tag = match post_change.kind {
            // 状态变更保持原有行为：obj_tag 为空串时也按关联对象查询处理
            FlowTransitionActionChangeKind::State => Some(post_change.obj_tag.clone().unwrap_or_default()),
            FlowTransitionActionChangeKind::Var => post_change.obj_tag.clone().filter(|tag| !tag.is_empty()),
        };
        let Some(rel_tag) = rel_tag else {
            return Ok(PostActionTarget {
                rel_tag: None,
                rel_bus_obj_ids: vec![],
            });
        };
        let mut resp = FlowExternalServ::do_fetch_rel_obj(
            &flow_model.tag,
            &flow_inst_detail.id,
            &flow_inst_detail.rel_business_obj_id,
            vec![(rel_tag.clone(), post_change.obj_tag_rel_kind.clone())],
            ctx,
            funs,
        )
        .await?;
        Ok(PostActionTarget {
            rel_tag: Some(rel_tag),
            rel_bus_obj_ids: resp.rel_bus_objs.pop().map(|rel_bus_obj| rel_bus_obj.rel_bus_obj_ids).unwrap_or_default(),
        })
    }

    /// 判断后置动作是否命中当前实例的 current_vars。
    /// 未配置或条件为空时视为命中；条件配置无法解析时视为命中，避免错误配置把动作丢掉。
    fn check_post_action_current_vars(post_change: &FlowTransitionPostActionInfo, flow_inst_detail: &FlowInstDetailResp) -> bool {
        let Some(conds) = post_change.current_vars_conds.as_ref().filter(|conds| !conds.is_empty()) else {
            return true;
        };
        let check_vars = flow_inst_detail.current_vars.clone().unwrap_or_default();
        BasicQueryCondInfo::check_or_and_conds(conds, &check_vars).unwrap_or(true)
    }

    // 对字段修改的配置信息进行预处理
    async fn prepare_var_change_info(
        flow_inst_detail: &FlowInstDetailResp,
        change_info: &FlowTransitionActionByVarChangeInfo,
        funs: &TardisFunsInst,
        ctx: &TardisContext,
    ) -> TardisResult<FlowTransitionActionByVarChangeInfo> {
        let mut result = change_info.clone();
        if let Some(changed_kind) = &result.changed_kind {
            match changed_kind {
                FlowTransitionActionByVarChangeInfoChangedKind::AutoGetOperateTime => {
                    result.changed_val = Some(json!(Local::now().to_rfc3339_opts(SecondsFormat::Millis, true)));
                    result.changed_kind = Some(FlowTransitionActionByVarChangeInfoChangedKind::ChangeContent);
                }
                FlowTransitionActionByVarChangeInfoChangedKind::AddOrSub => {
                    if result.changed_val.is_some()
                        && result.changed_val.clone().unwrap_or(json!({})).is_object()
                        && result.changed_val.clone().unwrap_or(json!({})).as_object().filter(|map| map.get("value").is_some()).is_some()
                        && result.changed_val.clone().unwrap_or(json!({})).as_object().filter(|map| map.get("op").is_some()).is_some()
                    {
                        let original_value =
                            if let Some(custom_value) = FlowInstServ::find_var_by_inst_id(flow_inst_detail, &format!("custom_{}", result.var_name), funs, ctx).await? {
                                Some(custom_value)
                            } else if let Some(original_value) = FlowInstServ::find_var_by_inst_id(flow_inst_detail, &result.var_name, funs, ctx).await? {
                                Some(original_value)
                            } else {
                                Some(json!(""))
                            };

                        let target_value = result
                            .changed_val
                            .clone()
                            .unwrap_or(json!({}))
                            .as_object()
                            .map(|map| map.get("value").cloned().unwrap_or(json!({})))
                            .unwrap_or(json!({}))
                            .as_str()
                            .unwrap_or_default()
                            .parse::<f64>()
                            .unwrap_or_default();
                        let changed_op = result
                            .changed_val
                            .clone()
                            .unwrap_or(json!({}))
                            .as_object()
                            .map(|map| map.get("op").cloned().unwrap_or(json!({})))
                            .unwrap_or(json!({}))
                            .as_str()
                            .unwrap_or_default()
                            .to_string();
                        if let Some(original_value) = original_value {
                            result.changed_kind = Some(FlowTransitionActionByVarChangeInfoChangedKind::ChangeContent);
                            let original_value = if let Some(v) = original_value.as_str() {
                                Decimal::from_str(v).unwrap_or_default()
                            } else if let Some(v) = original_value.as_i64() {
                                Decimal::from_i64(v).unwrap_or_default()
                            } else if let Some(v) = original_value.as_f64() {
                                Decimal::from_f64(v).unwrap_or_default()
                            } else {
                                Decimal::new(0, 0)
                            };
                            match changed_op.as_str() {
                                "add" => result.changed_val = Some(json!((original_value + Decimal::from_str(&target_value.to_string()).unwrap_or_default()))),
                                "sub" => result.changed_val = Some(json!((original_value - Decimal::from_str(&target_value.to_string()).unwrap_or_default()))),
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            };
        }
        Ok(result)
    }

    async fn find_inst_ids_by_rel_obj_ids(
        flow_model: &FlowModelDetailResp,
        rel_bus_obj_ids: Vec<String>,
        change_info: &FlowTransitionActionByStateChangeInfo,
        funs: &TardisFunsInst,
        ctx: &TardisContext,
    ) -> TardisResult<Vec<String>> {
        let mut result_rel_obj_ids = Self::filter_rel_obj_ids_by_state(&rel_bus_obj_ids, &change_info.obj_current_state_id, funs, ctx).await?;

        if let Some(change_condition) = change_info.change_condition.clone() {
            // Check mismatch rel_obj_ids and filter them
            let mut mismatch_rel_obj_ids = vec![];
            for rel_obj_id in result_rel_obj_ids.iter() {
                if change_condition.current {
                    // collect rel tags
                    let mut rel_tags = vec![];
                    for condition_item in change_condition.conditions.iter() {
                        if condition_item.obj_tag.is_some() && !condition_item.state_id.is_empty() {
                            rel_tags.push((condition_item.obj_tag.clone().unwrap_or_default(), condition_item.obj_tag_rel_kind.clone()));
                        }
                    }
                    let inst_id = FlowInstServ::get_inst_ids_by_rel_business_obj_id(vec![rel_obj_id.clone()], true, funs, ctx).await?.pop().unwrap_or_default();
                    let tag = if change_info.obj_tag_rel_kind == Some(TagRelKind::ParentOrSub) {
                        &flow_model.tag
                    } else {
                        &change_info.obj_tag
                    };
                    let resp = FlowExternalServ::do_fetch_rel_obj(tag, &inst_id, rel_obj_id, rel_tags, ctx, funs).await?;
                    if !resp.rel_bus_objs.is_empty() {
                        for rel_bus_obj in resp.rel_bus_objs {
                            let condition = change_condition
                                .conditions
                                .iter()
                                .find(|condition| condition.obj_tag.is_some() && condition.obj_tag.clone().unwrap_or_default() == rel_bus_obj.rel_tag.clone())
                                .cloned()
                                .unwrap_or_default();
                            let rel_obj_ids = Self::filter_rel_obj_ids_by_state(&rel_bus_obj.rel_bus_obj_ids, &Some(condition.state_id.clone()), funs, ctx).await?;
                            match condition.op {
                                StateChangeConditionOp::And => {
                                    if rel_bus_obj.rel_bus_obj_ids.is_empty() || rel_bus_obj.rel_bus_obj_ids.len() != rel_obj_ids.len() {
                                        mismatch_rel_obj_ids.push(rel_obj_id.clone());
                                        continue;
                                    }
                                }
                                StateChangeConditionOp::Or => {
                                    if rel_obj_ids.is_empty() {
                                        mismatch_rel_obj_ids.push(rel_obj_id.clone());
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            result_rel_obj_ids = result_rel_obj_ids.into_iter().filter(|result_rel_obj_id| !mismatch_rel_obj_ids.contains(result_rel_obj_id)).collect_vec();
        }

        let result = FlowInstServ::get_inst_ids_by_rel_business_obj_id(result_rel_obj_ids, true, funs, ctx).await?;
        Ok(result)
    }

    async fn filter_rel_obj_ids_by_state(
        rel_bus_obj_ids: &[String],
        obj_current_state_id: &Option<Vec<String>>,
        funs: &TardisFunsInst,
        _ctx: &TardisContext,
    ) -> TardisResult<Vec<String>> {
        #[derive(sea_orm::FromQueryResult)]
        pub struct FlowInstRelObjIdsResult {
            pub current_state_id: String,
            pub rel_business_obj_id: String,
        }
        let rel_insts = funs
            .db()
            .find_dtos::<FlowInstRelObjIdsResult>(
                Query::select()
                    .columns([flow_inst::Column::CurrentStateId, flow_inst::Column::RelBusinessObjId])
                    .from(flow_inst::Entity)
                    .and_where(Expr::col(flow_inst::Column::RelBusinessObjId).is_in(rel_bus_obj_ids))
                    .and_where(Expr::col(flow_inst::Column::Main).eq(true)),
            )
            .await?;
        // if rel_bus_obj_ids.len() != rel_insts.len() {
        //     return Err(funs.err().not_found("flow_inst", "do_post_change", "some flow instances not found", "404-flow-inst-not-found"));
        // }
        Ok(rel_insts
            .iter()
            .filter(|inst_result| {
                if let Some(obj_current_state_id) = obj_current_state_id.clone() {
                    if !obj_current_state_id.is_empty() && !obj_current_state_id.contains(&inst_result.current_state_id) {
                        return false;
                    }
                }
                true
            })
            .map(|inst_result| inst_result.rel_business_obj_id.clone())
            .collect_vec())
    }

    async fn do_modify_state_by_post_action(
        trigger_inst: &FlowInstDetailResp,
        rel_inst_ids: Vec<String>,
        change_info: &FlowTransitionActionByStateChangeInfo,
        modified_instance_transations: loop_check_helper::InstancesTransition,
        funs: &TardisFunsInst,
        ctx: &TardisContext,
    ) -> TardisResult<()> {
        let insts = FlowInstServ::find_detail(rel_inst_ids, None, None, funs, ctx).await?;
        let unfinished_approve_pairs = FlowInstServ::find_rel_business_obj_tag_pairs_with_unfinished_non_main_inst(
            insts.iter().map(|inst| inst.rel_business_obj_id.clone()).unique().collect(),
            insts.iter().map(|inst| inst.tag.clone()).unique().collect(),
            funs,
            ctx,
        )
        .await?;
        let mut child_state_changes = vec![];
        for rel_inst in insts {
            if unfinished_approve_pairs.contains(&(rel_inst.rel_business_obj_id.clone(), rel_inst.tag.clone())) {
                debug!(
                    "skip post action state change, unfinished approve flow exists, inst_id: {}, tag: {}, rel_business_obj_id: {}",
                    rel_inst.id, rel_inst.tag, rel_inst.rel_business_obj_id
                );
                continue;
            }
            // find transition
            let transition_resp = FlowInstServ::do_find_next_transitions(&rel_inst, None, &None, true, funs, ctx)
                .await?
                .next_flow_transitions
                .into_iter()
                .filter(|transition_detail| *transition_detail.next_flow_state_id == change_info.changed_state_id)
                .collect_vec()
                .pop();
            if let Some(transition) = transition_resp {
                let transfer_resp = FlowInstServ::transfer(
                    &rel_inst,
                    &FlowInstTransferReq {
                        flow_transition_id: transition.next_flow_transition_id,
                        message: None,
                        vars: None,
                    },
                    true,
                    FlowExternalCallbackOp::PostAction,
                    Some(trigger_inst.rel_business_obj_id.clone()),
                    modified_instance_transations.clone(),
                    ctx,
                    funs,
                )
                .await;
                let transfer_resp = match transfer_resp {
                    Ok(transfer_resp) => transfer_resp,
                    Err(e) => {
                        Self::flush_post_action_child_state_change_log(trigger_inst, std::mem::take(&mut child_state_changes), funs, ctx).await;
                        return Err(e);
                    }
                };
                if transfer_resp.prev_flow_state_id == rel_inst.current_state_id
                    && transfer_resp.prev_flow_state_id != transfer_resp.new_flow_state_id
                    && transfer_resp.new_flow_state_id == change_info.changed_state_id
                {
                    child_state_changes.push(PostActionChildStateChangeInfo {
                        child_tag: rel_inst.tag.clone(),
                        child_name: FlowLogServ::get_inst_display_name(&rel_inst),
                        prev_state_name: transfer_resp.prev_flow_state_name,
                        new_state_name: transfer_resp.new_flow_state_name,
                    });
                }
            } else {
                // 没有找到可用的流转时，直接更新实例状态
                if let Err(e) = FlowInstServ::unsafe_modify_state(
                    &FlowInstFilterReq {
                        ids: Some(vec![rel_inst.id.clone()]),
                        with_sub: Some(true),
                        ..Default::default()
                    },
                    &change_info.changed_state_id,
                    funs,
                    ctx,
                )
                .await
                {
                    Self::flush_post_action_child_state_change_log(trigger_inst, std::mem::take(&mut child_state_changes), funs, ctx).await;
                    return Err(e);
                }
            }
        }
        Self::flush_post_action_child_state_change_log(trigger_inst, child_state_changes, funs, ctx).await;
        Ok(())
    }

    async fn flush_post_action_child_state_change_log(
        trigger_inst: &FlowInstDetailResp,
        child_state_changes: Vec<PostActionChildStateChangeInfo>,
        funs: &TardisFunsInst,
        ctx: &TardisContext,
    ) {
        if child_state_changes.is_empty() {
            return;
        }
        if let Err(e) = FlowLogServ::add_post_action_child_state_change_log(trigger_inst, child_state_changes, false, funs, ctx).await {
            warn!("add post action child state change log failed, trigger_inst_id: {}, error: {:?}", trigger_inst.id, e);
        }
    }
}
