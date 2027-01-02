//! What a body in PL/pgSQL consists of. [`crate::parser`] reads it, and [`crate::routine`] runs it.

use std::sync::Arc;

use crate::ast::{Call, Expr, Stmt, Way};
use crate::error::Res;

/// A whole body.
#[derive(Debug)]
pub struct Code {
    pub block: Block,
    /// Number of expressions and statements in it: each has one of these numbers, for what is kept about it.
    pub size: usize,
    /// `#variable_conflict use_variable`
    pub variables_first: bool,
}

/// Something to calculate.
#[derive(Debug)]
pub struct Formula {
    pub id: usize,
    pub what: What,
}

#[derive(Debug)]
pub enum What {
    Expr(Expr),
    /// `count(*) FROM t`, which is the rest of a SELECT.
    Query(Box<Stmt>),
}

/// A statement of SQL.
#[derive(Debug)]
pub struct Sql {
    pub id: usize,
    pub stmt: Box<Stmt>,
}

#[derive(Debug)]
pub struct Block {
    pub label: String,
    pub vars: Vec<Var>,
    pub body: Vec<Line>,
    pub handlers: Vec<Handler>,
}

/// WHEN a OR b THEN ..
#[derive(Debug)]
pub struct Handler {
    /// Codes of errors; `others` is empty, and a class of errors ends with `000`.
    pub codes: Vec<String>,
    pub body: Vec<Line>,
}

#[derive(Debug)]
pub struct Var {
    pub name: String,
    pub kind: VarKind,
    pub constant: bool,
    pub not_null: bool,
    pub default: Option<Formula>,
}

#[derive(Debug)]
pub enum VarKind {
    /// A type as SQL, possibly with `%TYPE` or `%ROWTYPE` at the end.
    Type(String),
    /// Names and types of the arguments, and the query.
    Cursor(Vec<(String, String)>, Arc<Sql>),
    /// Another name for a variable.
    Alias(String),
}

/// `x`, `x.field`, `x[1]`
#[derive(Debug)]
pub struct Target {
    pub path: Vec<String>,
    pub index: Vec<Formula>,
}

/// INTO
#[derive(Debug, Default)]
pub struct Into {
    pub strict: bool,
    pub targets: Vec<Target>,
}

/// Where the rows of a loop or of RETURN QUERY come from.
#[derive(Debug)]
pub enum Source {
    Query(Sql),
    /// EXECUTE with USING
    Dynamic(Formula, Vec<Formula>),
    /// A cursor with its arguments.
    Cursor(String, Vec<Formula>),
}

#[derive(Debug)]
pub struct Line {
    pub number: u32,
    pub act: Act,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// Nobody gets to see it.
    Quiet,
    Info,
    Notice,
    Warning,
    Error,
}

#[derive(Debug)]
pub struct Raise {
    pub level: Level,
    /// Empty: none is given. RAISE alone is [`Act::RaiseAgain`].
    pub format: Option<String>,
    pub args: Vec<Formula>,
    /// The SQLSTATE that stands in place of the message.
    pub code: Option<String>,
    /// USING: names in lower case and their values.
    pub using: Vec<(String, Formula)>,
}

#[derive(Debug)]
pub enum Act {
    Assign(Target, Formula),
    If(Vec<(Formula, Vec<Line>)>, Vec<Line>),
    /// Without ELSE, it is an error if nothing fits.
    Case(Option<Formula>, Vec<(Vec<Formula>, Vec<Line>)>, Option<Vec<Line>>),
    Loop(String, Vec<Line>),
    While(String, Formula, Vec<Line>),
    Count {
        label: String,
        var: String,
        reverse: bool,
        from: Formula,
        to: Formula,
        step: Option<Formula>,
        body: Vec<Line>,
    },
    Rows {
        label: String,
        targets: Vec<Target>,
        source: Source,
        body: Vec<Line>,
    },
    Each {
        label: String,
        target: Target,
        slice: bool,
        array: Formula,
        body: Vec<Line>,
    },
    /// EXIT, or with `true` CONTINUE
    Leave(String, Option<Formula>, bool),
    Return(Option<Formula>),
    ReturnNext(Option<Formula>),
    ReturnQuery(Source),
    Raise(Box<Raise>),
    RaiseAgain,
    Assert(Formula, Option<Formula>),
    Sql(Sql, Option<Into>),
    /// SELECT without anybody who wants the result.
    Perform(Sql),
    Execute {
        text: Formula,
        into: Option<Into>,
        using: Vec<Formula>,
    },
    Diagnose(Vec<(Target, String)>),
    Block(Block),
    Open {
        cursor: String,
        source: Source,
    },
    Fetch {
        cursor: String,
        way: Way,
        into: Option<Into>,
    },
    Close(String),
    Call(Box<Call>, Vec<Option<Target>>, usize),
    Commit,
    Rollback,
    Nothing,
}

/// Read a body.
pub fn parse(text: &str) -> Res<Code> {
    crate::parser::parse_body(text)
}

/// The names of errors, without those that only belong to a server that is not one of ours.
const CONDITIONS: &[(&str, &str)] = &[
    ("warning", "01000"),
    ("no_data", "02000"),
    ("connection_exception", "08000"),
    ("connection_failure", "08006"),
    ("triggered_action_exception", "09000"),
    ("feature_not_supported", "0A000"),
    ("invalid_transaction_initiation", "0B000"),
    ("invalid_grantor", "0L000"),
    ("invalid_role_specification", "0P000"),
    ("case_not_found", "20000"),
    ("cardinality_violation", "21000"),
    ("data_exception", "22000"),
    ("string_data_right_truncation", "22001"),
    ("numeric_value_out_of_range", "22003"),
    ("null_value_not_allowed", "22004"),
    ("error_in_assignment", "22005"),
    ("invalid_datetime_format", "22007"),
    ("datetime_field_overflow", "22008"),
    ("invalid_time_zone_displacement_value", "22009"),
    ("escape_character_conflict", "2200B"),
    ("substring_error", "22011"),
    ("division_by_zero", "22012"),
    ("interval_field_overflow", "22015"),
    ("invalid_character_value_for_cast", "22018"),
    ("invalid_escape_character", "22019"),
    ("invalid_regular_expression", "2201B"),
    ("invalid_argument_for_logarithm", "2201E"),
    ("invalid_argument_for_power_function", "2201F"),
    ("invalid_row_count_in_limit_clause", "2201W"),
    ("invalid_row_count_in_result_offset_clause", "2201X"),
    ("character_not_in_repertoire", "22021"),
    ("invalid_parameter_value", "22023"),
    ("invalid_escape_sequence", "22025"),
    ("string_data_length_mismatch", "22026"),
    ("array_subscript_error", "2202E"),
    ("floating_point_exception", "22P01"),
    ("invalid_text_representation", "22P02"),
    ("invalid_binary_representation", "22P03"),
    ("bad_copy_file_format", "22P04"),
    ("untranslatable_character", "22P05"),
    ("invalid_json_text", "22032"),
    ("integrity_constraint_violation", "23000"),
    ("restrict_violation", "23001"),
    ("not_null_violation", "23502"),
    ("foreign_key_violation", "23503"),
    ("unique_violation", "23505"),
    ("check_violation", "23514"),
    ("exclusion_violation", "23P01"),
    ("invalid_cursor_state", "24000"),
    ("invalid_transaction_state", "25000"),
    ("active_sql_transaction", "25001"),
    ("read_only_sql_transaction", "25006"),
    ("no_active_sql_transaction", "25P01"),
    ("in_failed_sql_transaction", "25P02"),
    ("idle_in_transaction_session_timeout", "25P03"),
    ("invalid_sql_statement_name", "26000"),
    ("triggered_data_change_violation", "27000"),
    ("invalid_authorization_specification", "28000"),
    ("invalid_password", "28P01"),
    ("dependent_objects_still_exist", "2BP01"),
    ("invalid_transaction_termination", "2D000"),
    ("sql_routine_exception", "2F000"),
    ("function_executed_no_return_statement", "2F005"),
    ("invalid_cursor_name", "34000"),
    ("external_routine_exception", "38000"),
    ("savepoint_exception", "3B000"),
    ("invalid_savepoint_specification", "3B001"),
    ("invalid_catalog_name", "3D000"),
    ("invalid_schema_name", "3F000"),
    ("transaction_rollback", "40000"),
    ("serialization_failure", "40001"),
    ("transaction_integrity_constraint_violation", "40002"),
    ("statement_completion_unknown", "40003"),
    ("deadlock_detected", "40P01"),
    ("syntax_error_or_access_rule_violation", "42000"),
    ("insufficient_privilege", "42501"),
    ("syntax_error", "42601"),
    ("invalid_name", "42602"),
    ("name_too_long", "42622"),
    ("duplicate_column", "42701"),
    ("ambiguous_column", "42702"),
    ("undefined_column", "42703"),
    ("undefined_object", "42704"),
    ("duplicate_object", "42710"),
    ("duplicate_alias", "42712"),
    ("duplicate_function", "42723"),
    ("ambiguous_function", "42725"),
    ("grouping_error", "42803"),
    ("datatype_mismatch", "42804"),
    ("wrong_object_type", "42809"),
    ("invalid_foreign_key", "42830"),
    ("cannot_coerce", "42846"),
    ("undefined_function", "42883"),
    ("reserved_name", "42939"),
    ("undefined_table", "42P01"),
    ("undefined_parameter", "42P02"),
    ("duplicate_cursor", "42P03"),
    ("duplicate_database", "42P04"),
    ("duplicate_prepared_statement", "42P05"),
    ("duplicate_schema", "42P06"),
    ("duplicate_table", "42P07"),
    ("ambiguous_parameter", "42P08"),
    ("invalid_column_reference", "42P10"),
    ("invalid_function_definition", "42P13"),
    ("invalid_table_definition", "42P16"),
    ("invalid_object_definition", "42P17"),
    ("indeterminate_datatype", "42P18"),
    ("with_check_option_violation", "44000"),
    ("insufficient_resources", "53000"),
    ("disk_full", "53100"),
    ("out_of_memory", "53200"),
    ("too_many_connections", "53300"),
    ("program_limit_exceeded", "54000"),
    ("statement_too_complex", "54001"),
    ("object_not_in_prerequisite_state", "55000"),
    ("object_in_use", "55006"),
    ("lock_not_available", "55P03"),
    ("operator_intervention", "57000"),
    ("query_canceled", "57014"),
    ("admin_shutdown", "57P01"),
    ("system_error", "58000"),
    ("io_error", "58030"),
    ("undefined_file", "58P01"),
    ("duplicate_file", "58P02"),
    ("plpgsql_error", "P0000"),
    ("raise_exception", "P0001"),
    ("no_data_found", "P0002"),
    ("too_many_rows", "P0003"),
    ("assert_failure", "P0004"),
    ("internal_error", "XX000"),
    ("data_corrupted", "XX001"),
];

/// The code of an error by its name.
pub fn code_of(name: &str) -> Option<&'static str> {
    CONDITIONS.iter().find(|c| c.0 == name).map(|c| c.1)
}

/// The name of an error by its code.
pub fn name_of(code: &str) -> Option<&'static str> {
    CONDITIONS.iter().find(|c| c.1 == code).map(|c| c.0)
}

/// Does `WHEN` with this code catch an error? An empty one is OTHERS.
pub fn catches(code: &str, error: &str) -> bool {
    match code {
        // These two only go to whoever asks for them.
        "" => !matches!(error, "57014" | "P0004"),
        c if c.ends_with("000") => error.starts_with(&c[..2]),
        c => c == error,
    }
}
