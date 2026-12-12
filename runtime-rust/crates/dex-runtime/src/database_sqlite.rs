//! Heap-backed `android.database.sqlite` emulation for Tier-1 games and apps.
//!
//! The runtime has no real SQLite engine; instead this module keeps a per-database
//! schemaless row store on the managed heap:
//! - `SQLiteOpenHelper` stores the configured name/version and lazily allocates one
//!   `SQLiteDatabase` handle per helper instance (returned by both
//!   `getReadableDatabase()` and `getWritableDatabase()`).
//! - `SQLiteDatabase` keeps one synthetic table object per touched table name;
//!   each row is a clone of the `ContentValues` map handed to `insert()`.
//! - `query()`/`rawQuery()` return a managed `android.database.Cursor` snapshot over
//!   the matching rows. Selection clauses support `col = ?` / `!=` / `<>` / `>` /
//!   `>=` / `<` / `<=` joined with AND, plus `col IN (?, ?, ...)`; bindings come from
//!   the String[] argument or are substituted into raw SQL text first.
//! - `ORDER BY col [ASC|DESC]` and `LIMIT n` are honoured in `rawQuery` and `query`.
//!
//! The app's own `SQLiteOpenHelper.onCreate(db)` cannot run from a native bridge
//! (it is guest DEX code), so tables are created implicitly on first write and
//! reads over never-written tables return an empty cursor instead of failing —
//! matching a freshly installed app's first run.
use crate::jni::{JniEnv, JniNativeRegistry};
use crate::types::Value;

const HELPER: &str = "Landroid/database/sqlite/SQLiteOpenHelper;";
const DATABASE: &str = "Landroid/database/sqlite/SQLiteDatabase;";
const CURSOR: &str = "Landroid/database/Cursor;";
const CONTENT_VALUES: &str = "Landroid/content/ContentValues;";
const TABLE_CLASS: &str = "Landroid/database/sqlite/SQLiteDatabase$StrideTable;";

macro_rules! define {
    ($jni:expr, $class:expr, $name:expr, $proto:expr, $handler:expr) => {
        if $jni.find($class, $name, $proto).is_none() {
            $jni.register($class, $name, $proto, $handler);
        }
    };
}

fn object_arg(args: &[Value], index: usize) -> Option<u32> {
    args.get(index).and_then(Value::as_object).filter(|id| *id != 0)
}

fn string_arg(env: &JniEnv<'_>, args: &[Value], index: usize) -> Option<String> {
    object_arg(args, index)
        .and_then(|id| env.get_string_utf(id).ok().map(str::to_owned))
}

fn int_arg(args: &[Value], index: usize) -> Option<i32> {
    args.get(index).map(Value::as_int)
}

fn long_arg(args: &[Value], index: usize) -> Option<i64> {
    args.get(index).map(Value::as_long)
}

fn double_arg(args: &[Value], index: usize) -> Option<f64> {
    args.get(index).map(Value::as_double)
}

/// Reads a Java String[] argument into host strings. `None` when the array is null.
fn string_array_arg(env: &JniEnv<'_>, args: &[Value], index: usize) -> Result<Option<Vec<String>>, String> {
    let Some(array_id) = object_arg(args, index) else { return Ok(None) };
    let length = env.heap.array_length(array_id).map_err(|e| format!("{e:?}"))?;
    let mut out = Vec::with_capacity(length);
    for position in 0..length {
        let element = env.heap.get_array_element(array_id, position as i32).map_err(|e| format!("{e:?}"))?;
        match element {
            Value::Object(id) if id != 0 => out.push(
                env.get_string_utf(id).map_err(|e| format!("{e:?}"))?.to_owned(),
            ),
            _ => out.push(String::new()),
        }
    }
    Ok(Some(out))
}

/// Reads the `Object` argument at `index` into a stored Value for ContentValues.
fn content_value_from(args: &[Value], index: usize) -> Value {
    args.get(index).copied().unwrap_or(Value::Null)
}

/// Converts a stored ContentValues value to its text form (like `value.toString()`).
fn value_to_text(env: &mut JniEnv<'_>, value: Value) -> Result<String, String> {
    match value {
        Value::Null | Value::Object(0) => Ok("null".to_owned()),
        Value::Int(v) => Ok(v.to_string()),
        Value::Long(v) => Ok(v.to_string()),
        Value::Float(v) => Ok(crate::java_lang::float_to_string(v)),
        Value::Double(v) => Ok(crate::java_lang::float_to_string(v as f32)),
        Value::Object(id) => {
            if let Ok(text) = env.get_string_utf(id) {
                return Ok(text.to_owned());
            }
            // Boxed number characters keep a "value" field.
            if let Ok(inner) = env.get_object_field(id, "value") {
                match inner {
                    Value::Null | Value::Object(0) => Ok("null".to_owned()),
                    Value::Int(v) => Ok(v.to_string()),
                    Value::Long(v) => Ok(v.to_string()),
                    Value::Float(v) => Ok(crate::java_lang::float_to_string(v)),
                    Value::Double(v) => Ok(crate::java_lang::float_to_string(v as f32)),
                    other => Ok(format!("{other:?}")),
                }
            } else {
                Ok(format!("{id:x}"))
            }
        }
        other => Ok(format!("{other:?}")),
    }
}

fn numeric_text(text: &str) -> Option<f64> {
    text.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

/// One `col <op> rhs` clause after binding substitution.
#[derive(Debug, Clone)]
struct SelectionClause {
    column: String,
    operator: &'static str,
    right: String,
}

/// Parses a WHERE clause with `?` bindings consumed in order. Supports AND only.
fn parse_selection(selection: &str, bindings: &[String]) -> Vec<SelectionClause> {
    let mut clauses = Vec::new();
    let mut binding_cursor = 0usize;
    let lowered = selection.trim().to_lowercase();
    let parts: Vec<&str> = lowered.split(" and ").collect();
    for part in parts {
        let part = part.trim().trim_matches(|c| c == '(' || c == ')').trim();
        if part.is_empty() || part == "1" {
            continue;
        }
        if let Some(rest) = part.strip_suffix(" is null").or_else(|| part.strip_suffix("is null")) {
            let column = rest.trim().trim_matches(|c| c == '(' || c == ')').trim();
            if !column.is_empty() {
                clauses.push(SelectionClause { column: column.to_owned(), operator: "IS NULL", right: String::new() });
            }
            continue;
        }
        if let Some(index) = part.find(" in (") {
            let column = part[..index].trim().to_owned();
            let items = &part[index + 4..];
            let items = items.strip_suffix(')').unwrap_or(items);
            let values: Vec<String> = items.split(',').map(|item| {
                let item = item.trim();
                if item == "?" {
                    let value = bindings.get(binding_cursor).cloned().unwrap_or_default();
                    binding_cursor += 1;
                    value
                } else {
                    item.trim_matches('\'').to_owned()
                }
            }).collect();
            clauses.push(SelectionClause { column, operator: "IN", right: values.join("\u{1}") });
            continue;
        }
        let mut operator: Option<(&'static str, usize)> = None;
        for candidate in ["!=", "<>", ">=", "<=", " like ", "=", ">", "<"] {
            if let Some(index) = part.find(candidate) {
                let slot: &'static str = match candidate.trim() {
                    "!=" | "<>" => "!=",
                    ">=" => ">=",
                    "<=" => "<=",
                    "like" => "LIKE",
                    "=" => "=",
                    ">" => ">",
                    "<" => "<",
                    _ => unreachable!("operator list above"),
                };
                operator = Some((slot, index));
                break;
            }
        }
        let Some((operator, index)) = operator else { continue };
        let column = part[..index].trim().to_owned();
        let mut right = part[index + if operator == "LIKE" { 6 } else { operator.len() }..].trim().to_owned();
        if right == "?" {
            right = bindings.get(binding_cursor).cloned().unwrap_or_default();
            binding_cursor += 1;
        } else {
            right = right.trim_matches('\'').to_owned();
        }
        if !column.is_empty() {
            clauses.push(SelectionClause { column, operator, right });
        }
    }
    clauses
}

fn compare_values(left_text: &str, right_text: &str, operator: &str) -> bool {
    let (left_num, right_num) = (numeric_text(left_text), numeric_text(right_text));
    let compare = |order: std::cmp::Ordering| -> bool {
        match operator {
            "=" => order == std::cmp::Ordering::Equal,
            "!=" => order != std::cmp::Ordering::Equal,
            ">" => order == std::cmp::Ordering::Greater,
            ">=" => order != std::cmp::Ordering::Less,
            "<" => order == std::cmp::Ordering::Less,
            "<=" => order != std::cmp::Ordering::Greater,
            _ => false,
        }
    };
    if let (Some(left), Some(right)) = (left_num, right_num) {
        return compare(left.partial_cmp(&right).unwrap_or(std::cmp::Ordering::Equal));
    }
    compare(left_text.cmp(right_text))
}

/// Evaluates the parsed selection against a cloned row object.
fn row_matches(env: &JniEnv<'_>, row_id: u32, clauses: &[SelectionClause]) -> Result<bool, String> {
    for clause in clauses {
        let stored = env.get_object_field(row_id, &format!("k_{}", clause.column))
            .ok()
            .filter(|value| *value != Value::Null && *value != Value::Object(0));
        let Some(stored) = stored else {
            return Ok(false);
        };
        let left_text: String = match stored {
            Value::Object(id) if env.get_string_utf(id).is_ok() =>
                env.get_string_utf(id).map_err(|e| format!("{e:?}"))?.to_owned(),
            Value::Object(id) => env.get_object_field(id, "value")
                .map(|value| match value {
                    Value::Int(v) => v.to_string(),
                    Value::Long(v) => v.to_string(),
                    Value::Float(v) => crate::java_lang::float_to_string(v),
                    Value::Double(v) => crate::java_lang::float_to_string(v as f32),
                    other => format!("{other:?}"),
                })
                .unwrap_or_default(),
            Value::Int(v) => v.to_string(),
            Value::Long(v) => v.to_string(),
            Value::Float(v) => crate::java_lang::float_to_string(v),
            Value::Double(v) => crate::java_lang::float_to_string(v as f32),
            other => format!("{other:?}"),
        };
        match clause.operator {
            "IS NULL" => {}
            "IN" => {
                let values: Vec<&str> = clause.right.split('\u{1}').collect();
                if !values.iter().any(|value| compare_values(&left_text, value.trim(), "=")) {
                    return Ok(false);
                }
            }
            "LIKE" => {
                let pattern = clause.right.trim_matches('%');
                if pattern.is_empty() {
                    continue;
                }
                if !left_text.to_lowercase().contains(&pattern.to_lowercase()) {
                    return Ok(false);
                }
            }
            operator => {
                if !compare_values(&left_text, &clause.right, operator) {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

/// Gets or creates the synthetic table object for `table` on the database handle.
fn table_object(env: &mut JniEnv<'_>, database_id: u32, table: &str) -> Result<u32, String> {
    let field = format!("tbl_{table}");
    if let Ok(Value::Object(existing)) = env.get_object_field(database_id, &field) {
        if existing != 0 {
            return Ok(existing);
        }
    }
    let table_id = env.heap.allocate_instance(TABLE_CLASS)
        .map_err(|error| format!("SQLite table allocation failed: {error:?}"))?;
    env.set_object_field(table_id, "row_count", Value::Int(0))?;
    env.set_object_field(database_id, &field, Value::Object(table_id))?;
    Ok(table_id)
}

fn table_row_count(env: &JniEnv<'_>, table_id: u32) -> Result<i32, String> {
    Ok(env.get_object_field(table_id, "row_count").map(|v| v.as_int()).unwrap_or(0))
}

/// Clones the source ContentValues map into an independent row object.
fn clone_row(env: &mut JniEnv<'_>, source_id: u32) -> Result<u32, String> {
    let names = env.heap.instance_field_names(source_id)
        .map_err(|error| format!("ContentValues field scan failed: {error:?}"))?;
    let row_id = env.heap.allocate_instance(CONTENT_VALUES)
        .map_err(|error| format!("SQLite row allocation failed: {error:?}"))?;
    for name in names {
        if let Ok(value) = env.get_object_field(source_id, &name) {
            env.set_object_field(row_id, &name, value)?;
        }
    }
    Ok(row_id)
}

fn collect_rows(env: &JniEnv<'_>, table_id: u32) -> Result<Vec<u32>, String> {
    let count = table_row_count(env, table_id)?;
    let mut rows = Vec::with_capacity(count.max(0) as usize);
    for index in 0..count {
        if let Ok(Value::Object(row)) = env.get_object_field(table_id, &format!("row_{index}")) {
            if row != 0 {
                rows.push(row);
            }
        }
    }
    Ok(rows)
}

/// Re-compacts the table's row list after deletions.
fn rewrite_rows(env: &mut JniEnv<'_>, table_id: u32, rows: &[u32]) -> Result<(), String> {
    let old_count = table_row_count(env, table_id)?;
    for index in 0..old_count {
        let field = format!("row_{index}");
        if env.get_object_field(table_id, &field).is_ok() {
            env.heap.remove_instance_field(table_id, &field)
                .map_err(|error| format!("SQLite row field removal failed: {error:?}"))?;
        }
    }
    for (index, row) in rows.iter().enumerate() {
        env.set_object_field(table_id, &format!("row_{index}"), Value::Object(*row))?;
    }
    env.set_object_field(table_id, "row_count", Value::Int(rows.len() as i32))?;
    Ok(())
}

/// UNION of every row's `k_` keys, in a stable order (first row's keys first).
fn union_columns(env: &mut JniEnv<'_>, rows: &[u32]) -> Result<Vec<String>, String> {
    let mut columns: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for &row in rows {
        let names = env.heap.instance_field_names(row)
            .map_err(|error| format!("SQLite row scan failed: {error:?}"))?;
        for name in names {
            if name.starts_with("k_") && seen.insert(name.clone()) {
                columns.push(name["k_".len()..].to_owned());
            }
        }
    }
    Ok(columns)
}

fn sort_key(env: &JniEnv<'_>, row: u32, column: &str) -> f64 {
    let value = env.get_object_field(row, &format!("k_{column}")).ok()
        .filter(|value| *value != Value::Null && *value != Value::Object(0));
    match value {
        Some(Value::Int(v)) => v as f64,
        Some(Value::Long(v)) => v as f64,
        Some(Value::Float(v)) => v as f64,
        Some(Value::Double(v)) => v,
        Some(Value::Object(id)) => {
            let text = env.get_string_utf(id).map(str::to_owned).unwrap_or_default();
            numeric_text(&text).unwrap_or(f64::NAN)
        }
        _ => f64::NAN,
    }
}

/// Builds the managed Cursor snapshot. `rows` are already filtered/sorted/limited.
fn build_cursor(
    env: &mut JniEnv<'_>,
    rows: Vec<u32>,
    projection: Option<Vec<String>>,
) -> Result<u32, String> {
    let columns = match projection {
        Some(names) if !names.is_empty() => names,
        _ => union_columns(env, &rows)?,
    };
    let names_array = env.heap.allocate_array("[Ljava/lang/String;", columns.len() as i32)
        .map_err(|error| format!("Cursor column array allocation failed: {error:?}"))?;
    for (index, column) in columns.iter().enumerate() {
        let name_id = env.new_string_utf(column)?;
        env.heap.set_array_element(names_array, index as i32, Value::Object(name_id))
            .map_err(|error| format!("Cursor column write failed: {error:?}"))?;
    }
    let rows_array = env.heap.allocate_array("[Ljava/lang/Object;", rows.len() as i32)
        .map_err(|error| format!("Cursor row array allocation failed: {error:?}"))?;
    for (index, row) in rows.iter().enumerate() {
        env.heap.set_array_element(rows_array, index as i32, Value::Object(*row))
            .map_err(|error| format!("Cursor row write failed: {error:?}"))?;
    }
    let cursor_id = env.heap.allocate_instance(CURSOR)
        .map_err(|error| format!("Cursor allocation failed: {error:?}"))?;
    env.set_object_field(cursor_id, "names", Value::Object(names_array))?;
    env.set_object_field(cursor_id, "rows", Value::Object(rows_array))?;
    env.set_object_field(cursor_id, "position", Value::Int(-1))?;
    env.set_object_field(cursor_id, "closed", Value::Int(0))?;
    Ok(cursor_id)
}

/// Substitutes `?` placeholders in raw SQL with properly quoted bindings.
fn bind_raw_sql(sql: &str, bindings: &[String]) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut binding_cursor = 0usize;
    let mut chars = sql.chars().peekable();
    let mut in_string = false;
    while let Some(ch) = chars.next() {
        if ch == '\'' {
            in_string = !in_string;
            out.push(ch);
            continue;
        }
        if ch == '?' && !in_string {
            if let Some(binding) = bindings.get(binding_cursor) {
                binding_cursor += 1;
                if let Some(number) = numeric_text(binding) {
                    out.push_str(&format!("{number}"));
                } else {
                    out.push('\'');
                    out.push_str(binding.replace('\'', "''").as_str());
                    out.push('\'');
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

/// Extracts `ORDER BY col [ASC|DESC]` and `LIMIT n` from SQL text.
fn parse_sql_tail(sql_lower: &str) -> (Option<(String, bool)>, Option<usize>) {
    let mut order = None;
    if let Some(index) = sql_lower.find("order by") {
        let tail = sql_lower[index + "order by".len()..].trim();
        let tail = match tail.find(" limit ") {
            Some(limit_index) => &tail[..limit_index],
            None => tail,
        };
        let mut parts = tail.split_whitespace();
        if let Some(column) = parts.next() {
            let descending = parts.next().map(|token| token.eq_ignore_ascii_case("desc")).unwrap_or(false);
            order = Some((column.to_owned(), descending));
        }
    }
    let mut limit = None;
    if let Some(index) = sql_lower.find(" limit ") {
        let tail = sql_lower[index + " limit ".len()..].trim();
        if let Some(number) = tail.split(|c: char| !c.is_ascii_digit()).next() {
            limit = number.parse::<usize>().ok();
        }
    }
    (order, limit)
}

fn open_database_handle(env: &mut JniEnv<'_>, helper_id: u32) -> Result<u32, String> {
    if let Ok(Value::Object(existing)) = env.get_object_field(helper_id, "__stride_db_handle") {
        if existing != 0 {
            return Ok(existing);
        }
    }
    let database_id = env.heap.allocate_instance(DATABASE)
        .map_err(|error| format!("SQLiteDatabase allocation failed: {error:?}"))?;
    env.set_object_field(database_id, "__stride_db_open", Value::Int(1))?;
    env.set_object_field(database_id, "__stride_db_next_rowid", Value::Long(1))?;
    env.set_object_field(database_id, "version", Value::Int(0))?;
    env.set_object_field(helper_id, "__stride_db_handle", Value::Object(database_id))?;
    Ok(database_id)
}

fn database_arg(env: &mut JniEnv<'_>, args: &[Value]) -> Result<u32, String> {
    let database_id = object_arg(args, 0).ok_or("SQLiteDatabase receiver is null")?;
    let closed = env.get_object_field(database_id, "__stride_db_open").map(|v| v.as_int()).unwrap_or(0);
    if closed == 0 {
        return Err("java.lang.IllegalStateException: database is closed".to_owned());
    }
    Ok(database_id)
}

fn cursor_arg(env: &JniEnv<'_>, args: &[Value]) -> Result<u32, String> {
    let cursor_id = object_arg(args, 0).ok_or("Cursor receiver is null")?;
    let rows = env.get_object_field(cursor_id, "rows").map(|v| v.as_object()).unwrap_or(None).unwrap_or(0);
    let names = env.get_object_field(cursor_id, "names").map(|v| v.as_object()).unwrap_or(None).unwrap_or(0);
    if rows == 0 || names == 0 {
        return Err("Cursor receiver has no snapshot".to_owned());
    }
    Ok(cursor_id)
}

/// Extracts the table name from `FROM <table>` in raw SQL.
fn table_from_sql(sql: &str) -> Option<String> {
    let lowered = sql.to_lowercase();
    let index = lowered.find(" from ")?;
    let tail = sql[index + 5..].trim_start();
    let table: String = tail.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$').collect();
    (!table.is_empty()).then_some(table)
}

/// Runs the shared filter/sort/limit pipeline for query() and rawQuery().
fn snapshot_rows(
    env: &mut JniEnv<'_>,
    database_id: u32,
    table: &str,
    selection: Option<&str>,
    bindings: &[String],
    order: Option<(String, bool)>,
    limit: Option<usize>,
) -> Result<u32, String> {
    let table_id = table_object(env, database_id, table)?;
    let mut rows = collect_rows(env, table_id)?;
    if let Some(selection) = selection.filter(|text| !text.trim().is_empty()) {
        let clauses = parse_selection(selection, bindings);
        let mut kept = Vec::with_capacity(rows.len());
        for row in rows {
            if row_matches(env, row, &clauses)? {
                kept.push(row);
            }
        }
        rows = kept;
    }
    if let Some((column, descending)) = order {
        rows.sort_by(|left, right| {
            let (a, b) = (sort_key(env, *left, &column), sort_key(env, *right, &column));
            let base = match (a.is_nan(), b.is_nan()) {
                (false, false) => a.partial_cmp(&b).unwrap_or(std::cmp::Ordering::Equal),
                (true, true) => std::cmp::Ordering::Equal,
                (true, false) => std::cmp::Ordering::Greater,
                (false, true) => std::cmp::Ordering::Less,
            };
            if descending { base.reverse() } else { base }
        });
    }
    if let Some(limit) = limit {
        rows.truncate(limit);
    }
    build_cursor(env, rows, None)
}

fn content_value_as_text(env: &mut JniEnv<'_>, args: &[Value]) -> Result<Option<Value>, String> {
        let receiver = object_arg(args, 0).ok_or("ContentValues receiver is null")?;
        let key = string_arg(env, args, 1).ok_or("ContentValues key is null")?;
        let stored = env.get_object_field(receiver, &format!("k_{key}")).unwrap_or(Value::Null);
        if stored == Value::Null || stored == Value::Object(0) {
            return Ok(None);
        }
        let text = value_to_text(env, stored)?;
        let string_id = env.new_string_utf(&text)?;
        Ok(Some(Value::Object(string_id)))
}

fn cursor_column_index(env: &mut JniEnv<'_>, args: &[Value], throw: bool) -> Result<Option<Value>, String> {
        let cursor = cursor_arg(env, args)?;
        let wanted = string_arg(env, args, 1).ok_or("Cursor column name is null")?;
        let names = env.get_object_field(cursor, "names")?.as_object().unwrap_or(0);
        let count = env.heap.array_length(names).map_err(|e| format!("{e:?}"))?;
        for index in 0..count {
            let element = env.heap.get_array_element(names, index as i32).map_err(|e| format!("{e:?}"))?;
            if let Value::Object(id) = element {
                if env.get_string_utf(id).map(|s| s == wanted.as_str()).unwrap_or(false) {
                    return Ok(Some(Value::Int(index as i32)));
                }
            }
        }
        if throw {
            return Err(format!("java.lang.IllegalArgumentException: column '{wanted}' does not exist"));
        }
        Ok(Some(Value::Int(-1)))
}

fn cursor_read_column(env: &mut JniEnv<'_>, args: &[Value], mode: u8) -> Result<Option<Value>, String> {
        let cursor = cursor_arg(env, args)?;
        let index = int_arg(args, 1).unwrap_or(0);
        let position = env.get_object_field(cursor, "position").map(|v| v.as_int()).unwrap_or(-1);
        let rows = env.get_object_field(cursor, "rows")?.as_object().unwrap_or(0);
        let names = env.get_object_field(cursor, "names")?.as_object().unwrap_or(0);
        if position < 0 {
            return Err("java.lang.IllegalStateException: cursor position is before the first row".to_owned());
        }
        if (position as usize) >= env.heap.array_length(rows).map_err(|e| format!("{e:?}"))? {
            return Err("java.lang.IllegalStateException: cursor position is after the last row".to_owned());
        }
        if index < 0 || (index as usize) >= env.heap.array_length(names).map_err(|e| format!("{e:?}"))? {
            return Err(format!("java.lang.IndexOutOfBoundsException: column index {index}"));
        }
        let row = env.heap.get_array_element(rows, position).map_err(|e| format!("{e:?}"))?;
        let Value::Object(row_id) = row else { return Ok(None) };
        if row_id == 0 { return Ok(None); }
        let name_element = env.heap.get_array_element(names, index).map_err(|e| format!("{e:?}"))?;
        let Value::Object(name_id) = name_element else { return Ok(None) };
        let column = env.get_string_utf(name_id).map_err(|e| format!("{e:?}"))?.to_owned();
        let stored = env.get_object_field(row_id, &format!("k_{column}")).unwrap_or(Value::Null);
        match mode {
            b't' => {
                if stored == Value::Null || stored == Value::Object(0) { return Ok(None); }
                let text = value_to_text(env, stored)?;
                Ok(Some(Value::Object(env.new_string_utf(&text)?)))
            }
            b'i' => Ok(Some(match stored {
                Value::Int(v) => Value::Int(v),
                Value::Long(v) => Value::Int(v as i32),
                Value::Double(v) => Value::Int(v as i32),
                Value::Float(v) => Value::Int(v as i32),
                Value::Object(id) => Value::Int(env.get_string_utf(id).ok().and_then(|t| t.trim().parse::<i32>().ok()).unwrap_or_else(|| env.get_object_field(id, "value").map(|v| v.as_int()).unwrap_or(0))),
                _ => Value::Int(0),
            })),
            b'l' => Ok(Some(match stored {
                Value::Long(v) => Value::Long(v),
                Value::Int(v) => Value::Long(v as i64),
                Value::Double(v) => Value::Long(v as i64),
                Value::Float(v) => Value::Long(v as i64),
                Value::Object(id) => Value::Long(env.get_object_field(id, "value").map(|v| v.as_long()).unwrap_or(0)),
                _ => Value::Long(0),
            })),
            b'd' => Ok(Some(match stored {
                Value::Double(v) => Value::Double(v),
                Value::Float(v) => Value::Double(v as f64),
                Value::Int(v) => Value::Double(v as f64),
                Value::Long(v) => Value::Double(v as f64),
                Value::Object(id) => Value::Double(env.get_object_field(id, "value").map(|v| v.as_double()).unwrap_or(0.0)),
                _ => Value::Double(0.0),
            })),
            b'f' => Ok(Some(match stored {
                Value::Float(v) => Value::Float(v),
                Value::Double(v) => Value::Float(v as f32),
                Value::Int(v) => Value::Float(v as f32),
                Value::Long(v) => Value::Float(v as f32),
                _ => Value::Float(0.0),
            })),
            b'z' => Ok(Some(Value::Int(i32::from(match stored {
                Value::Int(v) => v != 0,
                Value::Long(v) => v != 0,
                Value::Object(id) => env.get_string_utf(id).map(|t| t == "true" || t == "1").unwrap_or(false),
                _ => false,
            })))),
            b'n' => Ok(Some(Value::Int(i32::from(stored == Value::Null || stored == Value::Object(0))))),
            _ => Ok(None),
        }
}

fn cursor_get_count(env: &mut JniEnv<'_>, args: &[Value]) -> Result<Option<Value>, String> {
        let cursor = cursor_arg(env, args)?;
        let rows = env.get_object_field(cursor, "rows")?.as_object().unwrap_or(0);
        let count = env.heap.array_length(rows).map_err(|e| format!("{e:?}"))?;
        Ok(Some(Value::Int(count as i32)))
}

pub(crate) fn register_database_bridges(jni: &mut JniNativeRegistry) {
    // ---------- android.content.ContentValues ----------
    for proto in ["()V", "(I)V"] {
        define!(jni, CONTENT_VALUES, "<init>", proto, |env, args| {
            let receiver = object_arg(args, 0).ok_or("ContentValues receiver is null")?;
            let _ = env.heap.get(receiver).map_err(|e| format!("{e:?}"))?;
            Ok(None)
        });
    }
    let put_handler = |env: &mut JniEnv<'_>, args: &[Value]| -> Result<Option<Value>, String> {
        let receiver = object_arg(args, 0).ok_or("ContentValues receiver is null")?;
        let key = string_arg(env, args, 1).ok_or("ContentValues key is null")?;
        if key.is_empty() { return Ok(None); }
        env.set_object_field(receiver, &format!("k_{key}"), content_value_from(args, 2))?;
        Ok(None)
    };
    for proto in [
        "(Ljava/lang/String;Ljava/lang/Byte;)V",
        "(Ljava/lang/String;Ljava/lang/Short;)V",
        "(Ljava/lang/String;Ljava/lang/Integer;)V",
        "(Ljava/lang/String;Ljava/lang/Long;)V",
        "(Ljava/lang/String;Ljava/lang/Float;)V",
        "(Ljava/lang/String;Ljava/lang/Double;)V",
        "(Ljava/lang/String;Ljava/lang/Boolean;)V",
        "(Ljava/lang/String;Ljava/lang/String;)V",
        "(Ljava/lang/String;[B)V",
        "(Ljava/lang/String;Ljava/lang/Object;)V",
    ] {
        define!(jni, CONTENT_VALUES, "put", proto, put_handler);
    }
    define!(jni, CONTENT_VALUES, "putNull", "(Ljava/lang/String;)V", |env, args| {
        let receiver = object_arg(args, 0).ok_or("ContentValues receiver is null")?;
        let key = string_arg(env, args, 1).ok_or("ContentValues key is null")?;
        env.set_object_field(receiver, &format!("k_{key}"), Value::Null)?;
        Ok(None)
    });
    define!(jni, CONTENT_VALUES, "containsKey", "(Ljava/lang/String;)Z", |env, args| {
        let receiver = object_arg(args, 0).ok_or("ContentValues receiver is null")?;
        let key = string_arg(env, args, 1).ok_or("ContentValues key is null")?;
        let present = env.get_object_field(receiver, &format!("k_{key}"))
            .map(|value| value != Value::Null && value != Value::Object(0))
            .unwrap_or(false);
        Ok(Some(Value::Int(i32::from(present))))
    });
    define!(jni, CONTENT_VALUES, "remove", "(Ljava/lang/String;)V", |env, args| {
        let receiver = object_arg(args, 0).ok_or("ContentValues receiver is null")?;
        let key = string_arg(env, args, 1).ok_or("ContentValues key is null")?;
        let _ = env.heap.remove_instance_field(receiver, &format!("k_{key}"));
        Ok(None)
    });
    define!(jni, CONTENT_VALUES, "clear", "()V", |env, args| {
        let receiver = object_arg(args, 0).ok_or("ContentValues receiver is null")?;
        let names = env.heap.instance_field_names(receiver).map_err(|e| format!("{e:?}"))?;
        for name in names {
            let _ = env.heap.remove_instance_field(receiver, &name);
        }
        Ok(None)
    });
    define!(jni, CONTENT_VALUES, "size", "()I", |env, args| {
        let receiver = object_arg(args, 0).ok_or("ContentValues receiver is null")?;
        let names = env.heap.instance_field_names(receiver).map_err(|e| format!("{e:?}"))?;
        Ok(Some(Value::Int(names.iter().filter(|n| n.starts_with("k_")).count() as i32)))
    });
    define!(jni, CONTENT_VALUES, "getAsString", "(Ljava/lang/String;)Ljava/lang/String;", |env, args| {
        content_value_as_text(env, args)
    });
    define!(jni, CONTENT_VALUES, "getAsInteger", "(Ljava/lang/String;)Ljava/lang/Integer;", |env, args| {
        let receiver = object_arg(args, 0).ok_or("ContentValues receiver is null")?;
        let key = string_arg(env, args, 1).ok_or("ContentValues key is null")?;
        let stored = env.get_object_field(receiver, &format!("k_{key}")).unwrap_or(Value::Null);
        let value = match stored {
            Value::Int(v) => v,
            Value::Long(v) => v as i32,
            Value::Double(v) => v as i32,
            Value::Float(v) => v as i32,
            Value::Object(id) => env.get_object_field(id, "value").map(|v| v.as_int()).unwrap_or(0),
            Value::Null | Value::Object(0) => return Ok(None),
        };
        let boxed = env.heap.allocate_instance("Ljava/lang/Integer;")
            .map_err(|e| format!("{e:?}"))?;
        env.set_object_field(boxed, "value", Value::Int(value))?;
        Ok(Some(Value::Object(boxed)))
    });
    define!(jni, CONTENT_VALUES, "getAsLong", "(Ljava/lang/String;)Ljava/lang/Long;", |env, args| {
        let receiver = object_arg(args, 0).ok_or("ContentValues receiver is null")?;
        let key = string_arg(env, args, 1).ok_or("ContentValues key is null")?;
        let stored = env.get_object_field(receiver, &format!("k_{key}")).unwrap_or(Value::Null);
        let value = match stored {
            Value::Int(v) => v as i64,
            Value::Long(v) => v,
            Value::Double(v) => v as i64,
            Value::Float(v) => v as i64,
            Value::Object(id) => env.get_object_field(id, "value").map(|v| v.as_long()).unwrap_or(0),
            Value::Null | Value::Object(0) => return Ok(None),
        };
        let boxed = env.heap.allocate_instance("Ljava/lang/Long;")
            .map_err(|e| format!("{e:?}"))?;
        env.set_object_field(boxed, "value", Value::Long(value))?;
        Ok(Some(Value::Object(boxed)))
    });
    define!(jni, CONTENT_VALUES, "getAsDouble", "(Ljava/lang/String;)Ljava/lang/Double;", |env, args| {
        let receiver = object_arg(args, 0).ok_or("ContentValues receiver is null")?;
        let key = string_arg(env, args, 1).ok_or("ContentValues key is null")?;
        let stored = env.get_object_field(receiver, &format!("k_{key}")).unwrap_or(Value::Null);
        let value = match stored {
            Value::Int(v) => v as f64,
            Value::Long(v) => v as f64,
            Value::Double(v) => v,
            Value::Float(v) => v as f64,
            Value::Object(id) => env.get_object_field(id, "value").map(|v| v.as_double()).unwrap_or(0.0),
            Value::Null | Value::Object(0) => return Ok(None),
        };
        let boxed = env.heap.allocate_instance("Ljava/lang/Double;")
            .map_err(|e| format!("{e:?}"))?;
        env.set_object_field(boxed, "value", Value::Double(value))?;
        Ok(Some(Value::Object(boxed)))
    });
    define!(jni, CONTENT_VALUES, "getAsBoolean", "(Ljava/lang/String;)Ljava/lang/Boolean;", |env, args| {
        let receiver = object_arg(args, 0).ok_or("ContentValues receiver is null")?;
        let key = string_arg(env, args, 1).ok_or("ContentValues key is null")?;
        let stored = env.get_object_field(receiver, &format!("k_{key}")).unwrap_or(Value::Null);
        let value = match stored {
            Value::Int(v) => v != 0,
            Value::Long(v) => v != 0,
            Value::Object(id) => env.get_string_utf(id).map(|t| t == "true" || t == "1").unwrap_or(false),
            Value::Null | Value::Object(0) => return Ok(None),
            _ => false,
        };
        let boxed = env.heap.allocate_instance("Ljava/lang/Boolean;")
            .map_err(|e| format!("{e:?}"))?;
        env.set_object_field(boxed, "value", Value::Int(i32::from(value)))?;
        Ok(Some(Value::Object(boxed)))
    });

    // ---------- android.database.sqlite.SQLiteOpenHelper ----------
    for proto in [
        "(Landroid/content/Context;Ljava/lang/String;Landroid/database/sqlite/SQLiteDatabase$CursorFactory;I)V",
        "(Landroid/content/Context;Ljava/lang/String;Landroid/database/sqlite/SQLiteDatabase$CursorFactory;ILandroid/database/DatabaseErrorHandler;)V",
    ] {
        define!(jni, HELPER, "<init>", proto, |env, args| {
            let receiver = object_arg(args, 0).ok_or("SQLiteOpenHelper receiver is null")?;
            let name = string_arg(env, args, 1).unwrap_or_default();
            let version = int_arg(args, 3).unwrap_or(0);
            let name_id = env.new_string_utf(&name)?;
            env.set_object_field(receiver, "__stride_db_name", Value::Object(name_id))?;
            env.set_object_field(receiver, "__stride_db_version", Value::Int(version))?;
            Ok(None)
        });
    }
    for name in ["getWritableDatabase", "getReadableDatabase"] {
        define!(jni, HELPER, name, "()Landroid/database/sqlite/SQLiteDatabase;", |env, args| {
            let receiver = object_arg(args, 0).ok_or("SQLiteOpenHelper receiver is null")?;
            let database = open_database_handle(env, receiver)?;
            let version = env.get_object_field(receiver, "__stride_db_version").map(|v| v.as_int()).unwrap_or(0);
            env.set_object_field(database, "version", Value::Int(version))?;
            Ok(Some(Value::Object(database)))
        });
    }
    define!(jni, HELPER, "close", "()V", |env, args| {
        let receiver = object_arg(args, 0).ok_or("SQLiteOpenHelper receiver is null")?;
        if let Ok(Value::Object(handle)) = env.get_object_field(receiver, "__stride_db_handle") {
            if handle != 0 {
                let _ = env.set_object_field(handle, "__stride_db_open", Value::Int(0));
            }
        }
        env.set_object_field(receiver, "__stride_db_handle", Value::Null)?;
        Ok(None)
    });
    define!(jni, HELPER, "getDatabaseName", "()Ljava/lang/String;", |env, args| {
        let receiver = object_arg(args, 0).ok_or("SQLiteOpenHelper receiver is null")?;
        match env.get_object_field(receiver, "__stride_db_name") {
            Ok(Value::Object(id)) if id != 0 => Ok(Some(Value::Object(id))),
            _ => Ok(None),
        }
    });

    // ---------- android.database.sqlite.SQLiteDatabase ----------
    define!(jni, DATABASE, "execSQL", "(Ljava/lang/String;)V", |env, args| {
        let database = database_arg(env, args)?;
        if let Some(sql) = string_arg(env, args, 1) {
            let lowered = sql.to_lowercase();
            if lowered.starts_with("create table") {
                let body = sql[sql.find('(').unwrap_or(0)..].to_string();
                let _ = body;
            }
            let _ = database;
        }
        Ok(None)
    });
    define!(jni, DATABASE, "execSQL", "(Ljava/lang/String;[Ljava/lang/Object;)V", |env, args| {
        let database = database_arg(env, args)?;
        if let Some(sql) = string_arg(env, args, 1) {
            let lowered = sql.to_lowercase();
            if lowered.starts_with("insert into") {
                if let Some(values_id) = object_arg(args, 2) {
                    if let Some(table) = table_from_sql(&sql) {
                        let table_id = table_object(env, database, &table)?;
                        let count = table_row_count(env, table_id)?;
                        let row = clone_row(env, values_id)?;
                        env.set_object_field(table_id, &format!("row_{count}"), Value::Object(row))?;
                        env.set_object_field(table_id, "row_count", Value::Int(count + 1))?;
                        let next = env.get_object_field(database, "__stride_db_next_rowid").map(|v| v.as_long()).unwrap_or(1);
                        env.set_object_field(database, "__stride_db_next_rowid", Value::Long(next + 1))?;
                    }
                }
            }
        }
        Ok(None)
    });
    let insert_handler = |env: &mut JniEnv<'_>, args: &[Value]| -> Result<Option<Value>, String> {
        let database = database_arg(env, args)?;
        let Some(table) = string_arg(env, args, 1) else { return Err("SQLiteDatabase.insert table is null".to_owned()) };
        let rowid = env.get_object_field(database, "__stride_db_next_rowid").map(|v| v.as_long()).unwrap_or(1);
        match object_arg(args, 3) {
            Some(values_id) => {
                let table_id = table_object(env, database, &table)?;
                let count = table_row_count(env, table_id)?;
                let row = clone_row(env, values_id)?;
                env.set_object_field(table_id, &format!("row_{count}"), Value::Object(row))?;
                env.set_object_field(table_id, "row_count", Value::Int(count + 1))?;
                env.set_object_field(database, "__stride_db_next_rowid", Value::Long(rowid + 1))?;
                Ok(Some(Value::Long(rowid)))
            }
            None => Ok(Some(Value::Long(-1))),
        }
    };
    define!(jni, DATABASE, "insert", "(Ljava/lang/String;Ljava/lang/String;Landroid/content/ContentValues;)J", insert_handler);
    define!(jni, DATABASE, "insertOrThrow", "(Ljava/lang/String;Ljava/lang/String;Landroid/content/ContentValues;)J", insert_handler);
    define!(jni, DATABASE, "insertWithOnConflict", "(Ljava/lang/String;Ljava/lang/String;Landroid/content/ContentValues;I)J", insert_handler);
    define!(jni, DATABASE, "replace", "(Ljava/lang/String;Ljava/lang/String;Landroid/content/ContentValues;)J", insert_handler);
    define!(jni, DATABASE, "replaceOrThrow", "(Ljava/lang/String;Ljava/lang/String;Landroid/content/ContentValues;)J", insert_handler);
    define!(jni, DATABASE, "update", "(Ljava/lang/String;Landroid/content/ContentValues;Ljava/lang/String;[Ljava/lang/String;)I", |env, args| {
        update_rows(env, args)
    });
    define!(jni, DATABASE, "updateWithOnConflict", "(Ljava/lang/String;Landroid/content/ContentValues;Ljava/lang/String;[Ljava/lang/String;I)I", |env, args| {
        update_rows(env, args)
    });
    define!(jni, DATABASE, "delete", "(Ljava/lang/String;Ljava/lang/String;[Ljava/lang/String;)I", |env, args| {
        let database = database_arg(env, args)?;
        let table = string_arg(env, args, 1).ok_or("SQLiteDatabase.delete table is null")?;
        let table_id = table_object(env, database, &table)?;
        let rows = collect_rows(env, table_id)?;
        let selection = string_arg(env, args, 2);
        let bindings = string_array_arg(env, args, 3)?.unwrap_or_default();
        let clauses = selection.as_deref()
            .map(|text| parse_selection(text, &bindings))
            .unwrap_or_default();
        let kept: Vec<u32> = rows.into_iter()
            .filter(|row| !row_matches(env, *row, &clauses).unwrap_or(false))
            .collect();
        let removed = table_row_count(env, table_id)?.max(0) as usize - kept.len();
        rewrite_rows(env, table_id, &kept)?;
        Ok(Some(Value::Int(removed as i32)))
    });
    // query(table, projection, selection, args, groupBy, having, orderBy, limit)
    define!(jni, DATABASE, "query", "(Ljava/lang/String;[Ljava/lang/String;Ljava/lang/String;[Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Landroid/database/Cursor;", |env, args| {
        query_rows(env, args, 1, false)
    });
    define!(jni, DATABASE, "query", "(Ljava/lang/String;[Ljava/lang/String;Ljava/lang/String;[Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Landroid/database/Cursor;", |env, args| {
        query_rows(env, args, 1, true)
    });
    define!(jni, DATABASE, "rawQuery", "(Ljava/lang/String;[Ljava/lang/String;)Landroid/database/Cursor;", |env, args| {
        let database = database_arg(env, args)?;
        let sql = string_arg(env, args, 1).ok_or("SQLiteDatabase.rawQuery sql is null")?;
        let bindings = string_array_arg(env, args, 2)?.unwrap_or_default();
        let bound = bind_raw_sql(&sql, &bindings);
        let Some(table) = table_from_sql(&bound) else {
            return build_cursor(env, Vec::new(), None).map(|id| Some(Value::Object(id)));
        };
        let (order, limit) = parse_sql_tail(&bound.to_lowercase());
        snapshot_rows(env, database, &table, None, &[], order, limit).map(|id| Some(Value::Object(id)))
    });
    define!(jni, DATABASE, "rawQuery", "(Ljava/lang/String;[Ljava/lang/String;Landroid/os/CancellationSignal;)Landroid/database/Cursor;", |env, args| {
        let database = database_arg(env, args)?;
        let sql = string_arg(env, args, 1).ok_or("SQLiteDatabase.rawQuery sql is null")?;
        let bindings = string_array_arg(env, args, 2)?.unwrap_or_default();
        let bound = bind_raw_sql(&sql, &bindings);
        let Some(table) = table_from_sql(&bound) else {
            return build_cursor(env, Vec::new(), None).map(|id| Some(Value::Object(id)));
        };
        let (order, limit) = parse_sql_tail(&bound.to_lowercase());
        snapshot_rows(env, database, &table, None, &[], order, limit).map(|id| Some(Value::Object(id)))
    });
    define!(jni, DATABASE, "isOpen", "()Z", |env, args| {
        let database = object_arg(args, 0).ok_or("SQLiteDatabase receiver is null")?;
        let open = env.get_object_field(database, "__stride_db_open").map(|v| v.as_int()).unwrap_or(0);
        Ok(Some(Value::Int(i32::from(open != 0))))
    });
    define!(jni, DATABASE, "close", "()V", |env, args| {
        let database = object_arg(args, 0).ok_or("SQLiteDatabase receiver is null")?;
        env.set_object_field(database, "__stride_db_open", Value::Int(0))?;
        Ok(None)
    });
    define!(jni, DATABASE, "getVersion", "()I", |env, args| {
        let database = object_arg(args, 0).ok_or("SQLiteDatabase receiver is null")?;
        Ok(Some(Value::Int(env.get_object_field(database, "version").map(|v| v.as_int()).unwrap_or(0))))
    });
    define!(jni, DATABASE, "setVersion", "(I)V", |env, args| {
        let database = object_arg(args, 0).ok_or("SQLiteDatabase receiver is null")?;
        env.set_object_field(database, "version", Value::Int(int_arg(args, 1).unwrap_or(0)))?;
        Ok(None)
    });
    define!(jni, DATABASE, "beginTransaction", "()V", |env, args| {
        let database = object_arg(args, 0).ok_or("SQLiteDatabase receiver is null")?;
        env.set_object_field(database, "__stride_db_in_transaction", Value::Int(1))?;
        Ok(None)
    });
    define!(jni, DATABASE, "endTransaction", "()V", |env, args| {
        let database = object_arg(args, 0).ok_or("SQLiteDatabase receiver is null")?;
        env.set_object_field(database, "__stride_db_in_transaction", Value::Int(0))?;
        Ok(None)
    });
    define!(jni, DATABASE, "setTransactionSuccessful", "()V", |_env, _args| Ok(None));
    define!(jni, DATABASE, "inTransaction", "()Z", |env, args| {
        let database = object_arg(args, 0).ok_or("SQLiteDatabase receiver is null")?;
        Ok(Some(Value::Int(env.get_object_field(database, "__stride_db_in_transaction").map(|v| v.as_int()).unwrap_or(0))))
    });
    define!(jni, DATABASE, "isReadOnly", "()Z", |_env, _args| Ok(Some(Value::Int(0))));
    define!(jni, DATABASE, "isWriteAheadLoggingEnabled", "()Z", |_env, _args| Ok(Some(Value::Int(0))));

    // ---------- android.database.Cursor ----------
    define!(jni, CURSOR, "getCount", "()I", |env, args| cursor_get_count(env, args));
    define!(jni, CURSOR, "moveToFirst", "()Z", |env, args| {
        set_position(env, args, 0)
    });
    define!(jni, CURSOR, "moveToLast", "()Z", |env, args| {
        let cursor = cursor_arg(env, args)?;
        let rows = env.get_object_field(cursor, "rows")?.as_object().unwrap_or(0);
        let count = env.heap.array_length(rows).map_err(|e| format!("{e:?}"))?;
        set_position(env, args, count.saturating_sub(1) as i32)
    });
    define!(jni, CURSOR, "moveToNext", "()Z", |env, args| {
        let cursor = cursor_arg(env, args)?;
        let position = env.get_object_field(cursor, "position").map(|v| v.as_int()).unwrap_or(-1);
        set_position(env, args, position + 1)
    });
    define!(jni, CURSOR, "moveToPrevious", "()Z", |env, args| {
        let cursor = cursor_arg(env, args)?;
        let position = env.get_object_field(cursor, "position").map(|v| v.as_int()).unwrap_or(-1);
        set_position(env, args, position - 1)
    });
    define!(jni, CURSOR, "moveToPosition", "(I)Z", |env, args| {
        let position = int_arg(args, 1).unwrap_or(0);
        set_position(env, args, position)
    });
    define!(jni, CURSOR, "getPosition", "()I", |env, args| {
        let cursor = cursor_arg(env, args)?;
        Ok(Some(env.get_object_field(cursor, "position").unwrap_or(Value::Int(-1))))
    });
    define!(jni, CURSOR, "isBeforeFirst", "()Z", |env, args| {
        let cursor = cursor_arg(env, args)?;
        let position = env.get_object_field(cursor, "position").map(|v| v.as_int()).unwrap_or(-1);
        Ok(Some(Value::Int(i32::from(position < 0))))
    });
    define!(jni, CURSOR, "isAfterLast", "()Z", |env, args| {
        let cursor = cursor_arg(env, args)?;
        let rows = env.get_object_field(cursor, "rows")?.as_object().unwrap_or(0);
        let count = env.heap.array_length(rows).map_err(|e| format!("{e:?}"))? as i32;
        let position = env.get_object_field(cursor, "position").map(|v| v.as_int()).unwrap_or(-1);
        Ok(Some(Value::Int(i32::from(position >= count))))
    });
    define!(jni, CURSOR, "isFirst", "()Z", |env, args| {
        let cursor = cursor_arg(env, args)?;
        let position = env.get_object_field(cursor, "position").map(|v| v.as_int()).unwrap_or(-1);
        Ok(Some(Value::Int(i32::from(position == 0))))
    });
    define!(jni, CURSOR, "isLast", "()Z", |env, args| {
        let cursor = cursor_arg(env, args)?;
        let rows = env.get_object_field(cursor, "rows")?.as_object().unwrap_or(0);
        let count = env.heap.array_length(rows).map_err(|e| format!("{e:?}"))? as i32;
        let position = env.get_object_field(cursor, "position").map(|v| v.as_int()).unwrap_or(-1);
        Ok(Some(Value::Int(i32::from(count > 0 && position == count - 1))))
    });
    define!(jni, CURSOR, "isClosed", "()Z", |env, args| {
        let cursor = object_arg(args, 0).ok_or("Cursor receiver is null")?;
        Ok(Some(Value::Int(env.get_object_field(cursor, "closed").map(|v| v.as_int()).unwrap_or(0))))
    });
    define!(jni, CURSOR, "close", "()V", |env, args| {
        let cursor = object_arg(args, 0).ok_or("Cursor receiver is null")?;
        env.set_object_field(cursor, "closed", Value::Int(1))?;
        Ok(None)
    });
    define!(jni, CURSOR, "getColumnCount", "()I", |env, args| {
        let cursor = cursor_arg(env, args)?;
        let names = env.get_object_field(cursor, "names")?.as_object().unwrap_or(0);
        Ok(Some(Value::Int(env.heap.array_length(names).map_err(|e| format!("{e:?}"))? as i32)))
    });
    define!(jni, CURSOR, "getColumnNames", "()[Ljava/lang/String;", |env, args| {
        let cursor = cursor_arg(env, args)?;
        let names = env.get_object_field(cursor, "names")?.as_object().unwrap_or(0);
        Ok(Some(Value::Object(names)))
    });
    define!(jni, CURSOR, "getColumnIndex", "(Ljava/lang/String;)I", |env, args| {
        cursor_column_index(env, args, false)
    });
    define!(jni, CURSOR, "getColumnIndexOrThrow", "(Ljava/lang/String;)I", |env, args| {
        cursor_column_index(env, args, true)
    });
    define!(jni, CURSOR, "getColumnName", "(I)Ljava/lang/String;", |env, args| {
        let cursor = cursor_arg(env, args)?;
        let index = int_arg(args, 1).unwrap_or(0);
        let names = env.get_object_field(cursor, "names")?.as_object().unwrap_or(0);
        let count = env.heap.array_length(names).map_err(|e| format!("{e:?}"))?;
        if index < 0 || (index as usize) >= count {
            return Err(format!("java.lang.IndexOutOfBoundsException: column index {index}"));
        }
        let element = env.heap.get_array_element(names, index).map_err(|e| format!("{e:?}"))?;
        if let Value::Object(id) = element { return Ok(Some(Value::Object(id))); }
        Ok(None)
    });
    define!(jni, CURSOR, "getString", "(I)Ljava/lang/String;", |env, args| cursor_read_column(env, args, b't'));
    define!(jni, CURSOR, "getInt", "(I)I", |env, args| cursor_read_column(env, args, b'i'));
    define!(jni, CURSOR, "getLong", "(I)J", |env, args| cursor_read_column(env, args, b'l'));
    define!(jni, CURSOR, "getDouble", "(I)D", |env, args| cursor_read_column(env, args, b'd'));
    define!(jni, CURSOR, "getFloat", "(I)F", |env, args| cursor_read_column(env, args, b'f'));
    define!(jni, CURSOR, "getShort", "(I)S", |env, args| cursor_read_column(env, args, b'i'));
    define!(jni, CURSOR, "getBlob", "(I)[B", |env, args| cursor_read_column(env, args, b'n'));
    define!(jni, CURSOR, "isNull", "(I)Z", |env, args| cursor_read_column(env, args, b'n'));
    define!(jni, CURSOR, "requery", "()Z", |_env, _args| Ok(Some(Value::Int(1))));
}

fn set_position(env: &mut JniEnv<'_>, args: &[Value], position: i32) -> Result<Option<Value>, String> {
    let cursor = cursor_arg(env, args)?;
    let rows = env.get_object_field(cursor, "rows")?.as_object().unwrap_or(0);
    let count = env.heap.array_length(rows).map_err(|e| format!("{e:?}"))? as i32;
    if position >= 0 && position < count {
        env.set_object_field(cursor, "position", Value::Int(position))?;
        Ok(Some(Value::Int(1)))
    } else {
        // Java leaves the cursor after last / before first on failed moves.
        env.set_object_field(cursor, "position", Value::Int(position.max(count)))?;
        Ok(Some(Value::Int(0)))
    }
}

fn update_rows(env: &mut JniEnv<'_>, args: &[Value]) -> Result<Option<Value>, String> {
    let database = database_arg(env, args)?;
    let table = string_arg(env, args, 1).ok_or("SQLiteDatabase.update table is null")?;
    let table_id = table_object(env, database, &table)?;
    let rows = collect_rows(env, table_id)?;
    let selection = string_arg(env, args, 3);
    let bindings = string_array_arg(env, args, 4)?.unwrap_or_default();
    let clauses = selection.as_deref()
        .map(|text| parse_selection(text, &bindings))
        .unwrap_or_default();
    let values_id = object_arg(args, 2).ok_or("SQLiteDatabase.update values are null")?;
    let mut updated = 0usize;
    for row in rows {
        if row_matches(env, row, &clauses)? {
            let names = env.heap.instance_field_names(values_id)
                .map_err(|error| format!("ContentValues field scan failed: {error:?}"))?;
            for name in names {
                if let Ok(value) = env.get_object_field(values_id, &name) {
                    env.set_object_field(row, &name, value)?;
                }
            }
            updated += 1;
        }
    }
    Ok(Some(Value::Int(updated as i32)))
}

fn query_rows(env: &mut JniEnv<'_>, args: &[Value], table_index: usize, has_limit: bool) -> Result<Option<Value>, String> {
    let database = database_arg(env, args)?;
    let table = string_arg(env, args, table_index).ok_or("SQLiteDatabase.query table is null")?;
    let projection = string_array_arg(env, args, table_index + 1)?;
    let selection = string_arg(env, args, table_index + 2);
    let bindings = string_array_arg(env, args, table_index + 3)?.unwrap_or_default();
    let order_by = string_arg(env, args, table_index + 5);
    let limit_text = has_limit.then(|| string_arg(env, args, table_index + 7)).flatten();
    let order = order_by.as_deref().and_then(|text| {
        let mut parts = text.split_whitespace();
        let column = parts.next()?.to_owned();
        let descending = parts.next().map(|t| t.eq_ignore_ascii_case("desc")).unwrap_or(false);
        Some((column, descending))
    });
    let limit = limit_text.as_deref().and_then(|text| text.trim().parse::<usize>().ok());
    let cursor = snapshot_rows(env, database, &table, selection.as_deref(), &bindings, order, limit)?;
    if let Some(names) = projection.filter(|names| !names.is_empty()) {
        // Replace the auto-collected column list with the explicit projection.
        let names_array = env.heap.allocate_array("[Ljava/lang/String;", names.len() as i32)
            .map_err(|e| format!("{e:?}"))?;
        for (index, column) in names.iter().enumerate() {
            let name_id = env.new_string_utf(column)?;
            env.heap.set_array_element(names_array, index as i32, Value::Object(name_id))
                .map_err(|e| format!("{e:?}"))?;
        }
        env.set_object_field(cursor, "names", Value::Object(names_array))?;
    }
    Ok(Some(Value::Object(cursor)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_parses_bound_equality_and_order_limit() {
        let clauses = parse_selection("score = ? AND name = 'game'", &["12".to_owned()]);
        assert_eq!(clauses.len(), 2);
        assert_eq!(clauses[0].column, "score");
        assert_eq!(clauses[0].operator, "=");
        assert_eq!(clauses[0].right, "12");
        assert_eq!(clauses[1].right, "game");

        let (order, limit) = parse_sql_tail("select * from t order by score desc limit 3");
        let order = order.map(|(column, descending)| (column, descending));
        assert_eq!(order.as_ref().map(|(c, d)| (c.as_str(), *d)), Some(("score", true)));
        assert_eq!(limit, Some(3));
    }

    #[test]
    fn raw_sql_binds_and_quotes() {
        let bound = bind_raw_sql("SELECT * FROM t WHERE name = ? AND n = ?", &["o'neil".to_owned(), "5".to_owned()]);
        assert_eq!(bound, "SELECT * FROM t WHERE name = 'o''neil' AND n = 5");
    }

    #[test]
    fn table_name_extraction() {
        assert_eq!(table_from_sql("SELECT * FROM highscore ORDER BY score DESC"), Some("highscore".to_owned()));
        assert_eq!(table_from_sql("select count(*) from t2"), Some("t2".to_owned()));
        assert_eq!(table_from_sql("SELECT 1"), None);
    }
}
