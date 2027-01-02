//! The functions that statements can call. Names are looked up once, when a statement is read.

use std::sync::LazyLock;

use crate::hash::Map;

/// What a function needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Collects many rows.
    Aggregate,
    /// Looks at the rows around its own.
    Window,
    /// Returns rows.
    Rows,
    /// Only depends on its arguments (and on the time at which the transaction began).
    Pure,
    /// Reads or changes the session or the database.
    Live,
}

macro_rules! functions {
    ($($variant:ident $kind:ident $($name:literal)*;)*) => {
        /// A function.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum Func { $($variant),* }

        impl Func {
            pub fn kind(self) -> Kind {
                match self { $(Func::$variant => Kind::$kind),* }
            }
        }

        const NAMES: &[(&str, Func)] = &[$($(($name, Func::$variant),)*)*];
    };
}

functions! {
    // Aggregates
    Count Aggregate "count";
    Sum Aggregate "sum";
    Avg Aggregate "avg";
    Min Aggregate "min";
    Max Aggregate "max";
    BoolAnd Aggregate "bool_and" "every";
    BoolOr Aggregate "bool_or";
    StringAgg Aggregate "string_agg";
    ArrayAgg Aggregate "array_agg";
    JsonAgg Aggregate "json_agg";
    JsonbAgg Aggregate "jsonb_agg";
    JsonObjectAgg Aggregate "json_object_agg";
    JsonbObjectAgg Aggregate "jsonb_object_agg";
    StddevSamp Aggregate "stddev" "stddev_samp";
    StddevPop Aggregate "stddev_pop";
    VarSamp Aggregate "variance" "var_samp";
    VarPop Aggregate "var_pop";
    BitAndAgg Aggregate "bit_and";
    BitOrAgg Aggregate "bit_or";
    BitXorAgg Aggregate "bit_xor";
    AnyValue Aggregate "any_value";
    Corr Aggregate "corr";
    CovarPop Aggregate "covar_pop";
    CovarSamp Aggregate "covar_samp";
    PercentileCont Aggregate "percentile_cont";
    PercentileDisc Aggregate "percentile_disc";
    Mode Aggregate "mode";
    // Window functions
    RowNumber Window "row_number";
    Rank Window "rank";
    DenseRank Window "dense_rank";
    PercentRank Window "percent_rank";
    CumeDist Window "cume_dist";
    Ntile Window "ntile";
    Lag Window "lag";
    Lead Window "lead";
    FirstValue Window "first_value";
    LastValue Window "last_value";
    NthValue Window "nth_value";
    // Functions that return rows
    GenerateSeries Rows "generate_series";
    GenerateSubscripts Rows "generate_subscripts";
    Unnest Rows "unnest";
    JsonArrayElements Rows "json_array_elements" "jsonb_array_elements";
    JsonArrayElementsText Rows "json_array_elements_text" "jsonb_array_elements_text";
    JsonObjectKeys Rows "json_object_keys" "jsonb_object_keys";
    JsonEach Rows "json_each" "jsonb_each";
    JsonEachText Rows "json_each_text" "jsonb_each_text";
    JsonToRecordset Rows "json_to_recordset" "jsonb_to_recordset";
    JsonToRecord Rows "json_to_record" "jsonb_to_record";
    RegexpSplitToTable Rows "regexp_split_to_table";
    RegexpMatches Rows "regexp_matches";
    StringToTable Rows "string_to_table";
    PgGetKeywords Rows "pg_get_keywords";
    PgPartitionAncestors Rows "pg_partition_ancestors";
    PgOptionsToTable Rows "pg_options_to_table";
    PgExpandArray Rows "_pg_expandarray";
    PgListeningChannels Rows "pg_listening_channels";
    // Operators and syntax that become calls
    JsonGet Pure;
    JsonText Pure;
    JsonPath Pure "json_extract_path" "jsonb_extract_path";
    JsonPathText Pure "json_extract_path_text" "jsonb_extract_path_text";
    JsonHasKey Pure "jsonb_exists";
    JsonHasAny Pure "jsonb_exists_any";
    JsonHasAll Pure "jsonb_exists_all";
    JsonContains Pure "jsonb_contains";
    JsonCat Pure "jsonb_concat";
    JsonRemove Pure "jsonb_delete";
    JsonRemovePath Pure "jsonb_delete_path";
    Contains Pure;
    Overlaps Pure;
    BitAnd Pure;
    BitOr Pure;
    BitXor Pure;
    BitNot Pure;
    ShiftLeft Pure;
    ShiftRight Pure;
    // `(a, b)` as a value, the row of a table, and the position of a label in its type
    RowText Pure;
    EnumPlace Pure;
    // A value as JSON; the second argument is the number of its type.
    ToJson Pure;
    // GROUPING(..) before it is known what the rows are grouped by
    Grouping Pure "grouping";
    Variadic Pure;
    // `f(name => value)`
    NamedArg Pure;
    // `(row).name`, and the value in a place of a row that is a text
    Field Pure;
    Part Pure;
    // Functions that somebody made: the first argument is their number.
    User Live;
    UserRows Rows;
    PgTriggerDepth Live "pg_trigger_depth";
    PgGetFunctiondef Live "pg_get_functiondef";
    PgGetFunctionArguments Live "pg_get_function_arguments";
    PgGetFunctionIdentityArguments Live "pg_get_function_identity_arguments";
    PgGetFunctionResult Live "pg_get_function_result";
    PgGetTriggerdef Live "pg_get_triggerdef";
    IntervalMath Pure;
    TimeMath Pure;
    ArrayCat Pure "array_cat";
    ArrayAppend Pure "array_append";
    ArrayPrepend Pure "array_prepend";
    // `a[1] = x` in UPDATE
    SetElem Pure;
    EnumRange Pure "enum_range";
    EnumFirst Pure "enum_first";
    EnumLast Pure "enum_last";
    // `(a, b) OVERLAPS (c, d)`
    Periods Pure;
    SubstringSimilar Pure;
    ArrayElem Pure "array_elem";
    ArraySlice Pure;
    ArrayLit Pure;
    ArraySubquery Live;
    // Not known. Calling it is an error, except for helpers of the catalog.
    Unknown Live;
    // Texts
    Left Pure "left";
    Right Pure "right";
    Repeat Pure "repeat";
    Strpos Pure "strpos" "position";
    StartsWith Pure "starts_with";
    EndsWith Pure "ends_with";
    Replace Pure "replace";
    SplitPart Pure "split_part";
    Lpad Pure "lpad";
    Rpad Pure "rpad";
    Substr Pure "substr";
    Substring Pure "substring";
    Btrim Pure "btrim" "trim";
    Ltrim Pure "ltrim";
    Rtrim Pure "rtrim";
    Upper Pure "upper";
    Lower Pure "lower";
    Initcap Pure "initcap";
    Reverse Pure "reverse";
    Ascii Pure "ascii";
    Chr Pure "chr";
    QuoteIdent Pure "quote_ident";
    QuoteLiteral Pure "quote_literal";
    ToHex Pure "to_hex";
    Md5 Pure "md5";
    Length Pure "length" "char_length" "character_length";
    OctetLength Pure "octet_length";
    BitLength Pure "bit_length";
    Concat Pure "concat";
    ConcatWs Pure "concat_ws";
    Translate Pure "translate";
    Format Pure "format";
    Overlay Pure "overlay";
    QuoteNullable Pure "quote_nullable";
    SimilarTo Pure;
    LikeEscape Pure;
    RegexpReplace Pure "regexp_replace";
    RegexpMatch Pure "regexp_match";
    RegexpSplitToArray Pure "regexp_split_to_array";
    RegexpCount Pure "regexp_count";
    RegexpLike Pure "regexp_like";
    RegexpSubstr Pure "regexp_substr";
    RegexpInstr Pure "regexp_instr";
    StringToArray Pure "string_to_array";
    Encode Pure "encode";
    Decode Pure "decode";
    Sha224 Pure "sha224";
    Sha256 Pure "sha256";
    Sha384 Pure "sha384";
    Sha512 Pure "sha512";
    Digest Pure "digest";
    ConvertFrom Pure "convert_from";
    ConvertTo Pure "convert_to";
    ToChar Pure "to_char";
    ToNumber Pure "to_number";
    ToDate Pure "to_date";
    ToTimestamp Pure "to_timestamp";
    IsNormalized Pure "is_normalized";
    // Numbers
    Power Pure "power" "pow";
    Atan2 Pure "atan2";
    Div Pure "div";
    Mod Pure "mod";
    Round Pure "round";
    Trunc Pure "trunc";
    Log Pure "log";
    Log10 Pure "log10";
    Abs Pure "abs";
    Sign Pure "sign";
    Floor Pure "floor";
    Ceil Pure "ceil" "ceiling";
    Sqrt Pure "sqrt";
    Cbrt Pure "cbrt";
    Exp Pure "exp";
    Ln Pure "ln";
    Asin Pure "asin";
    Acos Pure "acos";
    Atan Pure "atan";
    Sin Pure "sin";
    Cos Pure "cos";
    Tan Pure "tan";
    Pi Pure "pi";
    Cot Pure "cot";
    Sinh Pure "sinh";
    Cosh Pure "cosh";
    Tanh Pure "tanh";
    Degrees Pure "degrees";
    Radians Pure "radians";
    Gcd Pure "gcd";
    Lcm Pure "lcm";
    Factorial Pure "factorial";
    WidthBucket Pure "width_bucket";
    Scale Pure "scale";
    MinScale Pure "min_scale";
    TrimScale Pure "trim_scale";
    // Dates
    Extract Pure "extract";
    DatePart Pure "date_part";
    DateTrunc Pure "date_trunc";
    Now Pure "now" "current_timestamp" "transaction_timestamp";
    Timezone Pure "timezone";
    Age Pure "age";
    MakeDate Pure "make_date";
    MakeTime Pure "make_time";
    MakeTimestamp Pure "make_timestamp";
    MakeTimestamptz Pure "make_timestamptz";
    MakeInterval Pure "make_interval";
    JustifyDays Pure "justify_days";
    JustifyHours Pure "justify_hours";
    JustifyInterval Pure "justify_interval";
    DateBin Pure "date_bin";
    IsFinite Pure "isfinite";
    // Arrays and JSON
    ArrayLower Pure "array_lower";
    ArrayUpper Pure "array_upper";
    ArrayLength Pure "array_length";
    Cardinality Pure "cardinality";
    ArrayToString Pure "array_to_string";
    ArrayNdims Pure "array_ndims";
    ArrayDims Pure "array_dims";
    ArrayRemove Pure "array_remove";
    ArrayReplace Pure "array_replace";
    ArrayPosition Pure "array_position";
    ArrayPositions Pure "array_positions";
    ArrayFill Pure "array_fill";
    TrimArray Pure "trim_array";
    JsonTypeof Pure "jsonb_typeof" "json_typeof";
    JsonBuildObject Pure "json_build_object" "jsonb_build_object";
    JsonBuildArray Pure "json_build_array" "jsonb_build_array";
    JsonValue Pure "to_json" "to_jsonb" "row_to_json" "array_to_json";
    JsonObject Pure "json_object" "jsonb_object";
    JsonArrayLength Pure "json_array_length" "jsonb_array_length";
    JsonStripNulls Pure "json_strip_nulls" "jsonb_strip_nulls";
    JsonbSet Pure "jsonb_set";
    JsonbInsert Pure "jsonb_insert";
    JsonbPretty Pure "jsonb_pretty";
    // Choices
    Coalesce Pure "coalesce";
    Nullif Pure "nullif";
    Greatest Pure "greatest";
    Least Pure "least";
    // Hashes of PostgreSQL
    Hashtext Pure "hashtext";
    HashtextExtended Pure "hashtextextended";
    // The server
    Version Pure "version";
    CurrentSchema Live "current_schema";
    CurrentSchemas Live "current_schemas";
    PgMyTempSchema Pure "pg_my_temp_schema";
    InetServerAddr Pure "inet_server_addr";
    InetServerPort Pure "inet_server_port";
    PgGetUserbyid Live "pg_get_userbyid";
    PgIsVisible Live "pg_table_is_visible" "pg_type_is_visible" "pg_function_is_visible" "pg_collation_is_visible"
        "pg_operator_is_visible" "pg_opclass_is_visible" "pg_opfamily_is_visible" "pg_conversion_is_visible"
        "pg_ts_config_is_visible" "pg_ts_dict_is_visible" "pg_ts_parser_is_visible" "pg_ts_template_is_visible"
        "pg_statistics_obj_is_visible";
    // About things that this server does not have
    PgNothing Pure "shobj_description" "pg_get_ruledef" "pg_get_statisticsobjdef" "pg_get_statisticsobjdef_columns"
        "pg_get_statisticsobjdef_expressions" "pg_get_partkeydef" "pg_get_partition_constraintdef"
        "pg_get_function_sqlbody" "pg_describe_object" "acldefault";
    PgTablespaceLocation Pure "pg_tablespace_location";
    Getdatabaseencoding Pure "getdatabaseencoding" "pg_client_encoding";
    PgRelationIsPublishable Pure "pg_relation_is_publishable";
    HasPrivilege Pure "has_database_privilege" "has_table_privilege" "has_schema_privilege" "has_function_privilege"
        "has_column_privilege" "has_any_column_privilege" "has_sequence_privilege" "has_type_privilege" "pg_has_role";
    PgWalLsnDiff Pure "pg_wal_lsn_diff";
    PgColumnSize Pure "pg_column_size";
    PgEncodingToChar Pure "pg_encoding_to_char";
    PgCharToEncoding Pure "pg_char_to_encoding";
    PgGetExpr Pure "pg_get_expr";
    PgSizePretty Pure "pg_size_pretty";
    PgTypeof Pure "pg_typeof";
    // Names of tables, types and so on as their numbers, and the names behind such numbers
    Regclass Live "regclass";
    Regtype Live "regtype";
    Regproc Live "regproc" "to_regproc";
    Regnamespace Live "regnamespace";
    Regoper Live "regoper" "regoperator";
    RegName Live;
    NowMs Pure "now_ms";
    CurrentDatabase Live "current_database" "current_catalog";
    CurrentUser Live "current_user" "session_user" "user";
    CurrentSetting Live "current_setting";
    SetConfig Live "set_config";
    PgBackendPid Live "pg_backend_pid";
    PgCancelBackend Live "pg_cancel_backend";
    PgTerminateBackend Live "pg_terminate_backend";
    PgAdvisoryXactLock Live "pg_advisory_xact_lock" "pg_advisory_xact_lock_shared";
    PgTryAdvisoryXactLock Live "pg_try_advisory_xact_lock" "pg_try_advisory_xact_lock_shared";
    PgAdvisoryLock Live "pg_advisory_lock" "pg_advisory_lock_shared";
    PgTryAdvisoryLock Live "pg_try_advisory_lock" "pg_try_advisory_lock_shared";
    PgAdvisoryUnlock Live "pg_advisory_unlock" "pg_advisory_unlock_shared";
    PgAdvisoryUnlockAll Live "pg_advisory_unlock_all";
    PgNotify Live "pg_notify";
    PgSleep Live "pg_sleep";
    ClockTimestamp Live "clock_timestamp";
    StatementTimestamp Live "statement_timestamp";
    PgIsInRecovery Live "pg_is_in_recovery";
    TxidCurrent Live "txid_current" "pg_current_xact_id";
    PgPromote Live "pg_promote";
    PgReloadConf Live "pg_reload_conf";
    PgBlockingPids Live "pg_blocking_pids";
    PgPostmasterStartTime Live "pg_postmaster_start_time";
    PgStatStatementsReset Live "pg_stat_statements_reset";
    Lastval Live "lastval";
    PgGetSerialSequence Live "pg_get_serial_sequence";
    PgGetViewdef Live "pg_get_viewdef";
    FormatType Live "format_type";
    ToRegtype Live "to_regtype";
    ToRegnamespace Live "to_regnamespace";
    ObjDescription Live "obj_description";
    ColDescription Live "col_description";
    GenRandomBytes Live "gen_random_bytes";
    GenRandomUuid Live "gen_random_uuid" "uuid_generate_v4";
    Random Live "random";
    Setval Live "setval";
    Nextval Live "nextval";
    Currval Live "currval";
    PgGetIndexdef Live "pg_get_indexdef";
    ToRegclass Live "to_regclass";
    PgGetConstraintdef Live "pg_get_constraintdef";
    PgDatabaseSize Live "pg_database_size" "pg_tablespace_size";
    PgTableSize Live "pg_table_size" "pg_relation_size" "pg_total_relation_size" "pg_indexes_size";
    PgCurrentWalLsn Live "pg_current_wal_lsn" "pg_current_wal_insert_lsn" "pg_current_wal_flush_lsn";
    PgLastWalReceiveLsn Live "pg_last_wal_receive_lsn" "pg_last_wal_replay_lsn";
    PgLastXactReplayTimestamp Live "pg_last_xact_replay_timestamp";
}

impl Func {
    /// The function with this name in lower case.
    pub fn named(name: &str) -> Func {
        static BY_NAME: LazyLock<Map<&str, Func>> = LazyLock::new(|| NAMES.iter().copied().collect());
        BY_NAME.get(name).copied().unwrap_or(Func::Unknown)
    }

    pub fn is_aggregate(self) -> bool {
        self.kind() == Kind::Aggregate
    }

    /// Does it need the session, but give the same for the same arguments as long as a statement runs?
    pub fn is_stable(self) -> bool {
        use Func::*;
        matches!(
            self,
            Regclass
                | Regtype
                | Regproc
                | Regnamespace
                | Regoper
                | RegName
                | ToRegclass
                | ToRegtype
                | ToRegnamespace
                | CurrentDatabase
                | CurrentUser
                | CurrentSchema
                | CurrentSchemas
                | PgIsVisible
                | PgGetUserbyid
                | CurrentSetting
                | PgBackendPid
                | StatementTimestamp
                | FormatType
                | PgIsInRecovery
                | PgPostmasterStartTime
                | PgGetSerialSequence
                | PgGetViewdef
                | PgGetIndexdef
                | PgGetConstraintdef
                | ObjDescription
                | ColDescription
        )
    }

    pub fn returns_rows(self) -> bool {
        self.kind() == Kind::Rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(Func::named("pow"), Func::Power);
        assert_eq!(Func::named("no_such_function"), Func::Unknown);
        assert!(Func::named("every").is_aggregate() && !Func::named("now").is_aggregate());
        let mut all: Vec<&str> = NAMES.iter().map(|n| n.0).collect();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), NAMES.len());
    }
}
