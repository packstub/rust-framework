//! The changes that SQLite can't make with `alter table`. SQLite keeps the definition of each
//! table and index as the SQL that created it, so these changes read that SQL, edit it, and
//! recreate the table or index from it.

use std::panic::Location;

use super::Statements;
use crate::Result;
use crate::db::Driver;
use crate::db::identifier::{TableName, quote};
use crate::error::ErrorInternals as _;

#[derive(Debug)]
pub(super) enum Task {
    Rebuild(Rebuild),
    RenameIndex {
        table: TableName,
        from: String,
        to: String,
    },
    /// Drop columns, with the indexes that cover them, which SQLite won't drop itself.
    DropColumns {
        table: TableName,
        columns: Vec<String>,
    },
}

/// The changes a rebuild makes to the table's definition.
#[derive(Debug)]
pub(super) struct Rebuild {
    pub(super) table: TableName,
    /// New columns, as definitions to append.
    pub(super) added: Vec<String>,
    /// Changed columns, by name, as the definitions that replace them.
    pub(super) changed: Vec<(String, String)>,
    /// Changed columns that the database now generates, so the rebuild can't copy their values.
    pub(super) generated: Vec<String>,
    /// Table constraints to append.
    pub(super) constraints: Vec<String>,
    /// Names of foreign keys and checks to remove.
    pub(super) dropped: Vec<String>,
    pub(super) drop_primary: bool,
}

impl Rebuild {
    pub(super) const fn new(table: TableName) -> Self {
        Self {
            table,
            added: Vec::new(),
            changed: Vec::new(),
            generated: Vec::new(),
            constraints: Vec::new(),
            dropped: Vec::new(),
            drop_primary: false,
        }
    }
}

pub(super) async fn run(
    tx: &mut (dyn Statements + Send + '_),
    location: &'static Location<'static>,
    task: Task,
) -> Result<()> {
    let result = match task {
        Task::Rebuild(rebuild) => self::rebuild(tx, location, rebuild).await,
        Task::RenameIndex { table, from, to } => rename_index(tx, location, &table, &from, &to).await,
        Task::DropColumns { table, columns } => drop_columns(tx, location, &table, &columns).await,
    };
    result.map_err(|error| error.at(location))
}

/// Follow SQLite's procedure for other table changes: create the new table under a temporary name,
/// copy the rows, drop the old table, rename the new one, and recreate the indexes and triggers.
async fn rebuild(
    tx: &mut (dyn Statements + Send + '_),
    location: &'static Location<'static>,
    rebuild: Rebuild,
) -> Result<()> {
    let (schema, table) = (rebuild.table.sqlite_schema(), rebuild.table.name.as_str());
    let master = format!("{}.sqlite_master", quote(Driver::Sqlite, schema));
    let Some(sql) = tx
        .query(format!(
            "select sql from {master} where type = 'table' and name = ? collate nocase"
        ))
        .at(location)
        .bind(table)
        .scalar::<String>()
        .await?
    else {
        return Err(crate::error::fail(format!(
            "SQLite has no table named `{}`",
            rebuild.table
        )));
    };
    let dependents: Vec<String> = tx
        .query(format!(
            "select sql from {master} where type in ('index', 'trigger') and tbl_name = ? collate nocase \
             and sql is not null order by type, name"
        ))
        .at(location)
        .bind(table)
        .select_as()
        .await?;
    let columns = tx
        .query("select name, hidden from pragma_table_xinfo(?, ?)".into())
        .at(location)
        .bind(table)
        .bind(schema)
        .select()
        .await?;
    let mut copied = Vec::new();
    for column in columns {
        let name: String = column.try_get("name")?;
        let hidden: i64 = column.try_get("hidden")?;
        if hidden == 0
            && !rebuild
                .generated
                .iter()
                .any(|generated| generated.eq_ignore_ascii_case(&name))
        {
            copied.push(quote(Driver::Sqlite, &name));
        }
    }
    refuse_cascades(tx, location, &master, schema, table).await?;

    let definition = Definition::parse(&sql)
        .ok_or_else(|| crate::error::fail(format!("can't read the definition of SQLite table `{}`", rebuild.table)))?;
    let temporary = format!("__temp__{table}");
    let qualified = |name: &str| format!("{}.{}", quote(Driver::Sqlite, schema), quote(Driver::Sqlite, name));
    let create = definition.rebuilt(&rebuild, &qualified(&temporary))?;
    // SQLite keeps sequences only for `autoincrement` tables, in a table it creates with the first one...
    let autoincrement = [&sql, &create]
        .iter()
        .all(|definition| words(definition).any(|word| word.eq_ignore_ascii_case("autoincrement")));
    let copied = copied.join(", ");
    let mut statements = vec![
        create,
        format!(
            "insert into {} ({copied}) select {copied} from {}",
            qualified(&temporary),
            qualified(table)
        ),
    ];
    // The new table's sequence starts from its largest copied key, so it would hand out the keys of...
    // deleted rows again. Carry the old table's sequence over instead...
    if autoincrement {
        let sequences = qualified("sqlite_sequence");
        statements.push(format!(
            "delete from {sequences} where name = {}",
            quote_text(&temporary)
        ));
        statements.push(format!(
            "insert into {sequences} (name, seq) select {}, seq from {sequences} where name = {} collate nocase",
            quote_text(&temporary),
            quote_text(table)
        ));
    }
    statements.push(format!("drop table {}", qualified(table)));
    for sql in statements {
        tx.query(sql).at(location).statement().await?;
    }
    rename_unchecked(tx, location, &qualified(&temporary), table).await?;
    for sql in dependents {
        tx.query(sql).at(location).statement().await?;
    }

    Ok(())
}

/// Rename the rebuilt table to the old one's name. SQLite checks every view and trigger that
/// names a table when it renames one, and the views that select from the dropped table fail that
/// check until the rename finishes, so turn the check off for the rename, as `legacy_alter_table`
/// does.
async fn rename_unchecked(
    tx: &mut (dyn Statements + Send + '_),
    location: &'static Location<'static>,
    from: &str,
    to: &str,
) -> Result<()> {
    let legacy = tx
        .query("pragma legacy_alter_table".into())
        .at(location)
        .scalar::<i64>()
        .await?;
    if legacy != Some(1) {
        tx.query("pragma legacy_alter_table = on".into())
            .at(location)
            .statement()
            .await?;
    }
    let renamed = tx
        .query(format!("alter table {from} rename to {}", quote(Driver::Sqlite, to)))
        .at(location)
        .statement()
        .await;
    if legacy != Some(1) {
        tx.query("pragma legacy_alter_table = off".into())
            .at(location)
            .statement()
            .await?;
    }
    renamed?;

    Ok(())
}

/// Drop columns in place. SQLite refuses to drop a column that an index covers, so drop the
/// indexes on it first, as the other databases do.
async fn drop_columns(
    tx: &mut (dyn Statements + Send + '_),
    location: &'static Location<'static>,
    table: &TableName,
    columns: &[String],
) -> Result<()> {
    let (schema, name) = (table.sqlite_schema(), table.name.as_str());
    let covering: Vec<String> = tx
        .query(
            "select distinct l.name from pragma_index_list(?, ?) l, pragma_index_info(l.name, ?) i \
             where l.origin = 'c' and i.name collate nocase in (select value from json_each(?))"
                .into(),
        )
        .at(location)
        .bind(name)
        .bind(schema)
        .bind(schema)
        .bind(serde_json::to_string(columns)?)
        .select_as()
        .await?;
    for index in covering {
        let sql = format!(
            "drop index {}.{}",
            quote(Driver::Sqlite, schema),
            quote(Driver::Sqlite, &index)
        );
        tx.query(sql).at(location).statement().await?;
    }
    for column in columns {
        let sql = format!(
            "alter table {}.{} drop column {}",
            quote(Driver::Sqlite, schema),
            quote(Driver::Sqlite, name),
            quote(Driver::Sqlite, column)
        );
        tx.query(sql).at(location).statement().await?;
    }

    Ok(())
}

/// Text as a SQLite string literal.
fn quote_text(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// Dropping the old table deletes its rows first, which would run the `on delete` actions of
/// rows in other tables that reference it, or fail on them. A change turns enforcement off before
/// its transaction begins, but SQLite ignores the setting inside a transaction the caller opened,
/// so refuse there instead.
async fn refuse_cascades(
    tx: &mut (dyn Statements + Send + '_),
    location: &'static Location<'static>,
    master: &str,
    schema: &str,
    table: &str,
) -> Result<()> {
    let enforced = tx
        .query("pragma foreign_keys".into())
        .at(location)
        .scalar::<i64>()
        .await?;
    if enforced != Some(1) {
        return Ok(());
    }
    let referencing: Vec<String> = tx
        .query(format!(
            "select distinct m.name from {master} m, pragma_foreign_key_list(m.name, ?) f \
             where m.type = 'table' and m.name <> ? collate nocase and f.\"table\" = ? collate nocase order by m.name"
        ))
        .at(location)
        .bind(schema)
        .bind(table)
        .bind(table)
        .select_as()
        .await?;
    for other in referencing {
        let sql = format!(
            "select exists (select 1 from {}.{})",
            quote(Driver::Sqlite, schema),
            quote(Driver::Sqlite, &other)
        );
        if tx.query(sql).at(location).scalar::<i64>().await? == Some(1) {
            return Err(crate::error::fail(format!(
                "SQLite can't rebuild table `{table}` inside a transaction while rows in `{other}` reference \
                     it: dropping the old table would run their foreign keys' `on delete` actions, and SQLite \
                     can't turn foreign keys off until the transaction ends. Make the change outside the \
                     transaction"
            )));
        }
    }

    Ok(())
}

/// Recreate an index under a new name from the SQL that created it.
async fn rename_index(
    tx: &mut (dyn Statements + Send + '_),
    location: &'static Location<'static>,
    table: &TableName,
    from: &str,
    to: &str,
) -> Result<()> {
    let schema = table.sqlite_schema();
    let master = format!("{}.sqlite_master", quote(Driver::Sqlite, schema));
    let sql = tx
        .query(format!(
            "select sql from {master} where type = 'index' and name = ? collate nocase"
        ))
        .at(location)
        .bind(from)
        .scalar::<Option<String>>()
        .await?;
    let Some(sql) = sql else {
        return Err(crate::error::fail(format!("SQLite has no index named `{from}`")));
    };
    let Some(sql) = sql else {
        return Err(crate::error::fail(format!(
            "SQLite can't rename index `{from}`, because a table constraint created it"
        )));
    };
    let renamed = renamed_index(&sql, to)
        .ok_or_else(|| crate::error::fail(format!("can't read the definition of SQLite index `{from}`")))?;
    let drop = format!(
        "drop index {}.{}",
        quote(Driver::Sqlite, schema),
        quote(Driver::Sqlite, from)
    );
    tx.query(drop).at(location).statement().await?;
    tx.query(renamed).at(location).statement().await?;

    Ok(())
}

/// A `create table` statement, split into its column definitions and table constraints.
#[derive(Debug)]
struct Definition<'s> {
    columns: Vec<&'s str>,
    constraints: Vec<&'s str>,
    /// Table options after the definitions, such as `strict`.
    options: &'s str,
}

impl<'s> Definition<'s> {
    fn parse(sql: &'s str) -> Option<Self> {
        let mut depth = 0;
        // The span from the current definition's first token to its last, which leaves out the...
        // comments around it, so a comment after the last definition can't swallow added ones...
        let mut definition: Option<(usize, usize)> = None;
        let mut definitions = Vec::new();
        let mut position = 0;
        while let Some((token_start, token_end)) = token(sql, position) {
            position = token_end;
            match &sql[token_start..token_end] {
                "(" if depth == 0 => {
                    depth = 1;
                    continue;
                }
                ")" if depth == 1 => {
                    let (start, end) = definition?;
                    definitions.push(&sql[start..end]);
                    let (columns, constraints) = definitions
                        .into_iter()
                        .partition(|definition| !is_constraint(definition));
                    return Some(Self {
                        columns,
                        constraints,
                        options: sql[token_end..].trim(),
                    });
                }
                "," if depth == 1 => {
                    let (start, end) = definition.take()?;
                    definitions.push(&sql[start..end]);
                    continue;
                }
                "(" => depth += 1,
                ")" => depth -= 1,
                _ => {}
            }
            if depth > 0 {
                let start = definition.map_or(token_start, |(start, _)| start);
                definition = Some((start, token_end));
            }
        }

        None
    }

    /// The `create table` statement for `table` with the blueprint's changes.
    fn rebuilt(&self, rebuild: &Rebuild, table: &str) -> Result<String> {
        let mut columns: Vec<String> = self.columns.iter().map(|column| (*column).to_owned()).collect();
        // A changed column keeps its key, as on the other databases, unless the blueprint drops it...
        let mut inline_primary_dropped = false;
        let mut kept_primary = None;
        for (name, definition) in &rebuild.changed {
            let Some(column) = columns
                .iter_mut()
                .find(|column| leading_name(column).eq_ignore_ascii_case(name))
            else {
                return Err(crate::error::fail(format!(
                    "table `{}` has no column `{name}` to change",
                    rebuild.table
                )));
            };
            if has_primary_key(column) && !has_primary_key(definition) {
                if rebuild.drop_primary {
                    inline_primary_dropped = true;
                } else if !rebuild.constraints.iter().any(|constraint| is_primary_key(constraint)) {
                    kept_primary = Some(format!("primary key ({})", quote(Driver::Sqlite, name)));
                }
            }
            column.clone_from(definition);
        }
        columns.extend(rebuild.added.iter().cloned());

        let mut constraints: Vec<&str> = self.constraints.clone();
        if let Some(primary) = &kept_primary {
            constraints.push(primary);
        }
        if rebuild.drop_primary && !inline_primary_dropped {
            let count = constraints.len();
            constraints.retain(|constraint| !is_primary_key(constraint));
            if constraints.len() == count {
                return Err(crate::error::fail(format!(
                    "table `{}` has no primary key that SQLite can drop; an auto-incrementing column keeps its key",
                    rebuild.table
                )));
            }
        }
        for name in &rebuild.dropped {
            let count = constraints.len();
            constraints.retain(|constraint| {
                !constraint_name(constraint).is_some_and(|other| other.eq_ignore_ascii_case(name))
            });
            if constraints.len() == count {
                return Err(crate::error::fail(format!(
                    "table `{}` has no foreign key or check named `{name}`",
                    rebuild.table
                )));
            }
        }

        let definitions: Vec<&str> = columns
            .iter()
            .map(String::as_str)
            .chain(constraints)
            .chain(rebuild.constraints.iter().map(String::as_str))
            .collect();
        let mut sql = format!("create table {table} ({})", definitions.join(", "));
        if !self.options.is_empty() {
            sql.push(' ');
            sql.push_str(self.options);
        }

        Ok(sql)
    }
}

/// Whether a definition is a table constraint. A column named like a keyword is quoted, so an
/// unquoted keyword starts a constraint.
fn is_constraint(definition: &str) -> bool {
    let Some((start, end)) = token(definition, 0) else {
        return false;
    };
    ["constraint", "primary", "unique", "check", "foreign"]
        .iter()
        .any(|keyword| definition[start..end].eq_ignore_ascii_case(keyword))
}

/// Whether a column definition makes its column the primary key, with `primary key` outside quotes.
fn has_primary_key(definition: &str) -> bool {
    let mut position = 0;
    let mut previous_primary = false;
    while let Some((start, end)) = token(definition, position) {
        position = end;
        let word = &definition[start..end];
        if previous_primary && word.eq_ignore_ascii_case("key") {
            return true;
        }
        previous_primary = word.eq_ignore_ascii_case("primary");
    }
    false
}

fn is_primary_key(constraint: &str) -> bool {
    let mut words = words(constraint);
    let first = words.next();
    let first = if first
        .as_deref()
        .is_some_and(|word| word.eq_ignore_ascii_case("constraint"))
    {
        words.next();
        words.next()
    } else {
        first
    };
    first.is_some_and(|word| word.eq_ignore_ascii_case("primary"))
}

fn constraint_name(constraint: &str) -> Option<String> {
    let mut words = words(constraint);
    if words.next()?.eq_ignore_ascii_case("constraint") {
        words.next()
    } else {
        None
    }
}

/// A definition's first identifier, unquoted.
fn leading_name(definition: &str) -> String {
    words(definition).next().unwrap_or_default()
}

/// The tokens of SQL, with quoted identifiers unquoted.
fn words(sql: &str) -> impl Iterator<Item = String> {
    let mut position = 0;
    std::iter::from_fn(move || {
        let (start, end) = token(sql, position)?;
        position = end;
        Some(unquote(&sql[start..end]))
    })
}

/// The `create index` statement with its index renamed to `to`.
fn renamed_index(sql: &str, to: &str) -> Option<String> {
    let mut position = 0;
    let mut name = None;
    while let Some((start, end)) = token(sql, position) {
        position = end;
        let word = &sql[start..end];
        if ["create", "unique", "index", "if", "not", "exists"]
            .iter()
            .any(|keyword| word.eq_ignore_ascii_case(keyword))
        {
            continue;
        }
        if word == "." {
            name = None;
            continue;
        }
        if word.eq_ignore_ascii_case("on") {
            break;
        }
        name = Some((start, end));
    }
    let (start, end) = name?;

    Some(format!("{}{}{}", &sql[..start], quote(Driver::Sqlite, to), &sql[end..]))
}

/// The next token from `from`: a quoted identifier or string, a word, or one other character.
/// Comments are skipped like whitespace.
fn token(sql: &str, from: usize) -> Option<(usize, usize)> {
    let start = after_blanks(sql, from);
    let mut chars = sql[start..].char_indices();
    let (_, first) = chars.next()?;
    let close = match first {
        '"' | '\'' | '`' => Some(first),
        '[' => Some(']'),
        _ => None,
    };
    if let Some(close) = close {
        let mut previous_closed = false;
        for (offset, c) in chars.by_ref() {
            if previous_closed {
                if c == close && first != '[' {
                    previous_closed = false;
                    continue;
                }
                return Some((start, start + offset));
            }
            if c == close {
                previous_closed = true;
            }
        }
        return Some((start, sql.len()));
    }
    if first.is_alphanumeric() || first == '_' {
        let end = sql[start..]
            .char_indices()
            .find(|(_, c)| !(c.is_alphanumeric() || *c == '_' || *c == '$'))
            .map_or(sql.len(), |(offset, _)| start + offset);
        return Some((start, end));
    }

    Some((start, start + first.len_utf8()))
}

/// The position after the whitespace and comments at `from`. SQLite keeps the comments of a
/// `create table` statement in its definition, as they were written.
fn after_blanks(sql: &str, mut from: usize) -> usize {
    loop {
        let rest = sql[from..].trim_start();
        from = sql.len() - rest.len();
        if let Some(comment) = rest.strip_prefix("--") {
            from += 2 + comment.find('\n').map_or(comment.len(), |end| end + 1);
        } else if let Some(comment) = rest.strip_prefix("/*") {
            from += 2 + comment.find("*/").map_or(comment.len(), |end| end + 2);
        } else {
            return from;
        }
    }
}

fn unquote(token: &str) -> String {
    let Some(first) = token.chars().next() else {
        return String::new();
    };
    match first {
        '"' | '\'' | '`' if token.len() >= 2 => {
            let quote = first.to_string();
            token[1..token.len() - 1].replace(&quote.repeat(2), &quote)
        }
        '[' if token.len() >= 2 => token[1..token.len() - 1].to_owned(),
        _ => token.to_owned(),
    }
}
