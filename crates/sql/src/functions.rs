//! 組み込み関数の必要な能力（仕様書 §9「必要な能力」）。
//!
//! この表にない関数は、SQL UDFとして解決できなければ拒否する（分類のない関数は拒否する）。
//! 関数を足すときは、能力を決めてからこの表に載せる。

use shirokuma_contracts::capability::Capabilities;

const R: Capabilities = Capabilities::READ;
const W: Capabilities = Capabilities::WRITE;
const A: Capabilities = Capabilities::ADMIN;
const E: Capabilities = Capabilities::EGRESS;

/// 組み込み関数と必要な能力。名前は大文字。
const AGGREGATE_AND_WINDOW: &[(&str, Capabilities)] = &[
    // 集約
    ("ANY_VALUE", R),
    ("APPROX_COUNT_DISTINCT", R),
    ("ARRAY_AGG", R),
    ("AVG", R),
    ("BITAND_AGG", R),
    ("BITOR_AGG", R),
    ("BITXOR_AGG", R),
    ("BOOLXOR_AGG", R),
    ("BOOLAND_AGG", R),
    ("BOOLOR_AGG", R),
    ("CORR", R),
    ("COUNT", R),
    ("COUNT_IF", R),
    ("COVAR_POP", R),
    ("COVAR_SAMP", R),
    ("LISTAGG", R),
    ("MAX", R),
    ("MEDIAN", R),
    ("MIN", R),
    ("MODE", R),
    ("RATIO_TO_REPORT", R),
    ("MAX_BY", R),
    ("MIN_BY", R),
    ("CONDITIONAL_TRUE_EVENT", R),
    ("PERCENTILE_CONT", R),
    ("PERCENTILE_DISC", R),
    ("STDDEV", R),
    ("STDDEV_POP", R),
    ("STDDEV_SAMP", R),
    ("SUM", R),
    ("VAR_POP", R),
    ("VAR_SAMP", R),
    ("REGR_SLOPE", R),
    ("REGR_INTERCEPT", R),
    ("REGR_COUNT", R),
    ("REGR_AVGX", R),
    ("REGR_AVGY", R),
    ("REGR_R2", R),
    ("REGR_SXX", R),
    ("REGR_SXY", R),
    ("REGR_SYY", R),
    ("VARIANCE", R),
    // ウィンドウ
    ("CUME_DIST", R),
    ("DENSE_RANK", R),
    ("FIRST_VALUE", R),
    ("LAG", R),
    ("LAST_VALUE", R),
    ("LEAD", R),
    ("NTH_VALUE", R),
    ("NTILE", R),
    ("PERCENT_RANK", R),
    ("RANK", R),
    ("ROW_NUMBER", R),
];
const SCALARS: &[(&str, Capabilities)] = &[
    // 条件・NULL
    ("BOOLAND", R),
    ("BOOLOR", R),
    ("BOOLXOR", R),
    ("BOOLNOT", R),
    ("COALESCE", R),
    ("DECODE", R),
    ("EQUAL_NULL", R),
    ("GREATEST", R),
    ("GREATEST_IGNORE_NULLS", R),
    ("IFF", R),
    ("IFNULL", R),
    ("LEAST", R),
    ("LEAST_IGNORE_NULLS", R),
    ("NULLIF", R),
    ("NULLIFZERO", R),
    ("NVL", R),
    ("NVL2", R),
    ("ZEROIFNULL", R),
    // 数値
    ("ABS", R),
    ("GETBIT", R),
    ("BITSHIFTLEFT", R),
    ("BITSHIFTRIGHT", R),
    ("BIT_SHIFTLEFT", R),
    ("BIT_SHIFTRIGHT", R),
    ("BIT_AND", R),
    ("BIT_OR", R),
    ("BIT_XOR", R),
    ("BIT_NOT", R),
    ("BITAND", R),
    ("BITOR", R),
    ("BITXOR", R),
    ("BITNOT", R),
    ("ACOS", R),
    ("ASIN", R),
    ("ATAN", R),
    ("ATAN2", R),
    ("CBRT", R),
    ("CEIL", R),
    ("CEILING", R),
    ("COS", R),
    ("DEGREES", R),
    ("DIV0", R),
    ("DIV0NULL", R),
    ("EXP", R),
    ("FLOOR", R),
    ("HAVERSINE", R),
    ("LN", R),
    ("LOG", R),
    ("MOD", R),
    ("PI", R),
    ("POW", R),
    ("POWER", R),
    ("RADIANS", R),
    ("RANDOM", R),
    ("ROUND", R),
    ("SIGN", R),
    ("SIN", R),
    ("SQRT", R),
    ("SQUARE", R),
    ("TAN", R),
    ("TRUNC", R),
    ("TRUNCATE", R),
    ("UNIFORM", R),
    // 文字列
    ("ASCII", R),
    ("UNICODE", R),
    ("BIT_LENGTH", R),
    ("BASE64_DECODE_STRING", R),
    ("BASE64_ENCODE", R),
    ("TRY_BASE64_DECODE_STRING", R),
    ("CHARINDEX", R),
    ("CHAR", R),
    ("CHR", R),
    ("CONCAT", R),
    ("CONCAT_WS", R),
    ("CONTAINS", R),
    ("EDITDISTANCE", R),
    ("ENDSWITH", R),
    ("HASH", R),
    ("ILIKE", R),
    ("INITCAP", R),
    ("INSERT", R),
    ("LEFT", R),
    ("LEN", R),
    ("LENGTH", R),
    ("LIKE", R),
    ("LOWER", R),
    ("LPAD", R),
    ("LTRIM", R),
    ("MD5", R),
    ("MD5_HEX", R),
    ("OCTET_LENGTH", R),
    ("POSITION", R),
    ("REGEXP_COUNT", R),
    ("REGEXP_INSTR", R),
    ("REGEXP_LIKE", R),
    ("REGEXP_REPLACE", R),
    ("REGEXP_SUBSTR", R),
    ("REPEAT", R),
    ("REPLACE", R),
    ("REVERSE", R),
    ("RIGHT", R),
    ("RLIKE", R),
    ("RPAD", R),
    ("RTRIM", R),
    ("SHA1", R),
    ("SHA1_HEX", R),
    ("SHA2", R),
    ("SHA2_HEX", R),
    ("RTRIMMED_LENGTH", R),
    ("SOUNDEX", R),
    ("SOUNDEX_P123", R),
    ("SPACE", R),
    ("SPLIT", R),
    ("SPLIT_PART", R),
    ("STARTSWITH", R),
    ("STRTOK", R),
    ("SUBSTR", R),
    ("SUBSTRING", R),
    ("TRANSLATE", R),
    ("TRIM", R),
    ("UPPER", R),
    ("UUID_STRING", R),
    // 日付・時刻
    ("ADD_MONTHS", R),
    ("CONVERT_TIMEZONE", R),
    ("CURRENT_DATE", R),
    ("CURRENT_TIME", R),
    ("CURRENT_TIMESTAMP", R),
    ("DATE_FROM_PARTS", R),
    ("DATE_PART", R),
    ("DATE_TRUNC", R),
    ("DATEADD", R),
    ("DATEDIFF", R),
    ("DAY", R),
    ("DAYNAME", R),
    ("DAYOFMONTH", R),
    ("DAYOFWEEK", R),
    ("DAYOFWEEKISO", R),
    ("DAYOFYEAR", R),
    ("GETDATE", R),
    ("HOUR", R),
    ("LAST_DAY", R),
    ("LOCALTIME", R),
    ("LOCALTIMESTAMP", R),
    ("MINUTE", R),
    ("MONTH", R),
    ("MONTHNAME", R),
    ("NEXT_DAY", R),
    ("PREVIOUS_DAY", R),
    ("QUARTER", R),
    ("SECOND", R),
    ("SYSDATE", R),
    ("TIME_FROM_PARTS", R),
    ("TIMEADD", R),
    ("TIMEDIFF", R),
    ("TIMESTAMP_FROM_PARTS", R),
    ("TIMESTAMPADD", R),
    ("TIMESTAMPDIFF", R),
    ("WEEK", R),
    ("WEEKISO", R),
    ("WEEKOFYEAR", R),
    ("YEAR", R),
    ("YEAROFWEEK", R),
    ("YEAROFWEEKISO", R),
    // 変換
    ("CAST", R),
    ("TO_BOOLEAN", R),
    ("TO_BINARY", R),
    ("TO_CHAR", R),
    ("TO_DATE", R),
    ("TO_DECIMAL", R),
    ("TO_DOUBLE", R),
    ("TO_NUMBER", R),
    ("TO_NUMERIC", R),
    ("TO_TIME", R),
    ("TO_TIMESTAMP", R),
    ("TO_TIMESTAMP_LTZ", R),
    ("TO_TIMESTAMP_NTZ", R),
    ("TO_TIMESTAMP_TZ", R),
    ("TO_VARCHAR", R),
    ("TRY_CAST", R),
    ("TRY_TO_BOOLEAN", R),
    ("TRY_TO_DATE", R),
    ("TRY_TO_DECIMAL", R),
    ("TRY_TO_DOUBLE", R),
    ("TRY_TO_NUMBER", R),
    ("TRY_TO_NUMERIC", R),
    ("TRY_TO_TIMESTAMP", R),
    ("TRY_TO_TIMESTAMP_NTZ", R),
    ("TRY_TO_TIMESTAMP_LTZ", R),
    // コンテキスト（仕様書 §5.1）
    ("CURRENT_ACCOUNT", R),
    ("CURRENT_AVAILABLE_ROLES", R),
    ("CURRENT_DATABASE", R),
    ("CURRENT_ROLE", R),
    ("CURRENT_SCHEMA", R),
    ("CURRENT_SECONDARY_ROLES", R),
    ("CURRENT_SESSION", R),
    ("CURRENT_STATEMENT", R),
    ("CURRENT_USER", R),
    ("CURRENT_WAREHOUSE", R),
    ("IS_ROLE_IN_SESSION", R),
    ("LAST_QUERY_ID", R),
    // 半構造化データ（仕様書 §10.1.1）
    ("PARSE_JSON", R),
    ("TRY_PARSE_JSON", R),
    ("TO_JSON", R),
    ("IS_NULL_VALUE", R),
    ("OBJECT_CONSTRUCT", R),
    ("OBJECT_CONSTRUCT_KEEP_NULL", R),
    ("STRIP_NULL_VALUE", R),
    ("OBJECT_DELETE", R),
    ("ARRAY_CONSTRUCT_COMPACT", R),
    ("ARRAY_CAT", R),
    ("ARRAY_SIZE", R),
    ("ARRAY_REVERSE", R),
    ("ARRAY_COMPACT", R),
    ("IS_ARRAY", R),
    ("IS_OBJECT", R),
    ("OBJECT_KEYS", R),
    // ベクトル演算（仕様書 §9.14.2、§10.1。外部送信なし）
    ("VECTOR_COSINE_SIMILARITY", R),
    ("VECTOR_INNER_PRODUCT", R),
    ("VECTOR_L2_DISTANCE", R),
    // 表関数
    ("FLATTEN", R),
    ("TABLE_SNAPSHOTS", R),
    ("TASK_HISTORY", R),
    ("RESULT_SCAN", R),
    ("GET_QUERY_OPERATOR_STATS", R),
    ("GET_DDL", R),
    ("POLICY_REFERENCES", R),
    ("TAG_REFERENCES", R),
    ("SPLIT_TO_TABLE", R),
    // 管理（仕様書 §9.12）
    ("SYSTEM$CANCEL_QUERY", A),
    // Stream（仕様書 §9.13.1）
    ("SYSTEM$STREAM_HAS_DATA", R),
    ("SHIROKUMA$STREAM_IS_RESERVED", R),
    // 外部送信（AIの関数）
    ("AI_AGG", E),
    ("AI_CLASSIFY", E),
    ("AI_COMPLETE", E),
    ("AI_COUNT_TOKENS", E),
    ("AI_EMBED", E),
    ("AI_EXTRACT", E),
    ("AI_FILTER", E),
    ("AI_PARSE_DOCUMENT", E),
    ("AI_REDACT", E),
    ("AI_SENTIMENT", E),
    ("AI_SIMILARITY", E),
    ("AI_SUMMARIZE", E),
    ("AI_SUMMARIZE_AGG", E),
    ("AI_TRANSCRIBE", E),
    ("AI_TRANSLATE", E),
];

/// 書き込みになる疑似列（`seq.NEXTVAL`）の名前。
pub const NEXTVAL: &str = "NEXTVAL";

/// All classified builtins, including the non-scalar functions.
pub const BUILTINS: &[(&str, Capabilities)] = &{
    let mut all = [("", R); AGGREGATE_AND_WINDOW.len() + SCALARS.len()];
    let (aggregate, scalar) = all.split_at_mut(AGGREGATE_AND_WINDOW.len());
    aggregate.copy_from_slice(AGGREGATE_AND_WINDOW);
    scalar.copy_from_slice(SCALARS);
    all
};

pub(crate) fn aggregate_or_window(name: &str) -> bool {
    AGGREGATE_AND_WINDOW.iter().any(|(n, _)| *n == name)
}

/// `SNOWFLAKE.CORTEX.*` は外部送信。
pub const CORTEX_SCHEMA: [&str; 2] = ["SNOWFLAKE", "CORTEX"];

/// 組み込み関数の能力。表になければ `None`。
pub fn builtin(name: &str) -> Option<Capabilities> {
    BUILTINS.iter().find(|(n, _)| *n == name).map(|(_, c)| *c)
}

/// 書込の疑似関数（表には載せず、`seq.NEXTVAL` の形で検出する）。
pub const fn nextval() -> Capabilities {
    W
}

/// SQLparserが括弧なしの関数として識別子に残す時刻キーワード。
pub fn nondeterministic_keyword(name: &str) -> bool {
    matches!(
        name,
        "CURRENT_TIMESTAMP"
            | "CURRENT_DATE"
            | "CURRENT_TIME"
            | "LOCALTIME"
            | "LOCALTIMESTAMP"
            | "SYSDATE"
    )
}

/// 結果が実行のたびに変わり得る組み込み関数とスキーマ付き関数（結果キャッシュから除外する）。
/// 文字列の部分一致ではなく、展開後のASTにある関数名で判定する。
pub fn nondeterministic(parts: &[String]) -> bool {
    if parts.len() == 3 && parts[..2] == CORTEX_SCHEMA {
        return true;
    }
    let [name] = parts else {
        return false;
    };
    matches!(
        name.as_str(),
        "RANDOM"
            | "UNIFORM"
            | "UUID_STRING"
            | "CURRENT_TIMESTAMP"
            | "CURRENT_DATE"
            | "CURRENT_TIME"
            | "LOCALTIME"
            | "LOCALTIMESTAMP"
            | "SYSDATE"
            | "GETDATE"
            | "NOW"
            | "CURRENT_SESSION"
            | "CURRENT_STATEMENT"
            | "LAST_QUERY_ID"
            | NEXTVAL
    ) || name.starts_with("AI_")
        || builtin(name)
            .is_some_and(|c| c.contains(shirokuma_contracts::capability::Capability::Egress))
}
