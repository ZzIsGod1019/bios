use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use tardis::{
    basic::{dto::TardisContext, result::TardisResult},
    db::reldb_client::{TardisRelDBClient, TardisRelDBlConnection},
};

use bios_basic::spi::{spi_funs::TypedSpiBsInst, spi_initializer};

use crate::log_constants::{self, CONFIG_TABLE_NAME};

/// 进程内已初始化完成的日志表：key 为 `schema|tag|mgr`，value 为表全限定名。
/// 表的创建是幂等的，但每次调用都会带来 2 次 CREATE TABLE + 1 次 CREATE INDEX + 1 次 information_schema 查询，
/// 在高频写日志的场景下这些语句会重复出现在同一次请求里，故首次成功初始化后直接复用。
static INITIALIZED_TABLES: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

fn initialized_tables() -> &'static Mutex<HashMap<String, String>> {
    INITIALIZED_TABLES.get_or_init(|| Mutex::new(HashMap::new()))
}

pub async fn init_table_and_conn(bs_inst: TypedSpiBsInst<'_, TardisRelDBClient>, tag: &str, ctx: &TardisContext, mgr: bool) -> TardisResult<(TardisRelDBlConnection, String)> {
    let schema_name = spi_initializer::common_pg::get_schema_name_from_context(ctx);
    let cache_key = format!("{schema_name}|{tag}|{mgr}");
    if let Some(table_name) = initialized_tables().lock().unwrap_or_else(|e| e.into_inner()).get(&cache_key).cloned() {
        return Ok((bs_inst.0.conn(), table_name));
    }

    //添加父表
    bs_inst
        .0
        .conn()
        .execute_one(
            &format!(
                r#"CREATE TABLE IF NOT EXISTS {schema_name}.{}(
                  idempotent_id varchar NOT NULL,
                  ts            timestamp with time zone NOT NULL DEFAULT CURRENT_TIMESTAMP,
                  key           varchar NOT NULL,
                  kind          varchar[] NOT NULL,
                  tag           varchar NOT NULL,
                  op            varchar NOT NULL,
                  content       jsonb NOT NULL,
                  data_source   varchar NOT NULL,
                  owner         varchar NOT NULL,
                  owner_name    varchar NOT NULL,
                  own_paths     varchar NOT NULL,
                  push          boolean NOT NULL DEFAULT false,
                  rel_key       varchar NOT NULL,
                  ext           jsonb NOT NULL,
                  disable       boolean NOT NULL DEFAULT false,
                  msg           varchar NOT NULL
                );"#,
                log_constants::PARENT_TABLE_NAME
            ),
            vec![],
        )
        .await?;

    //添加配置表
    bs_inst
        .0
        .conn()
        .execute_one(
            &format!(
                r#"CREATE TABLE IF NOT EXISTS {schema_name}.{CONFIG_TABLE_NAME}(
                  table_name VARCHAR NOT NULL,
                  ref_field VARCHAR NOT NULL
                );"#
            ),
            vec![],
        )
        .await?;

    //添加配置表索引
    bs_inst
        .0
        .conn()
        .execute_one(
            &format!(
                r#"
    CREATE INDEX IF NOT EXISTS {CONFIG_TABLE_NAME}_index1 ON {schema_name}.{CONFIG_TABLE_NAME} USING btree (table_name);
    "#
            ),
            vec![],
        )
        .await?;

    let (conn, table_name) = spi_initializer::common_pg::init_table_and_conn(
        bs_inst,
        ctx,
        mgr,
        Some(tag),
        log_constants::TABLE_LOG_FLAG_V2,
        "",
        Some(format!("{schema_name}.{}", crate::log_constants::PARENT_TABLE_NAME)),
        vec![
            ("kind", "gin"),
            ("ts", "btree"),
            ("key", "btree"),
            ("content", "gin"),
            ("ext", "gin"),
            ("data_source", "btree"),
            ("owner", "btree"),
            ("own_paths", "btree"),
            ("rel_key", "btree"),
            ("idempotent_id", "btree"),
            ("disable", "btree"),
            ("tag", "btree"),
            ("push", "btree"),
        ],
        None,
        None,
    )
    .await?;

    initialized_tables().lock().unwrap_or_else(|e| e.into_inner()).insert(cache_key, table_name.clone());
    Ok((conn, table_name))
}
