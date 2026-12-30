//! The definition of a new table, or the changes to an existing one, which the closure that
//! [`Schema::create`] and [`Schema::alter`] take builds on a [`Blueprint`].

use crate::db::identifier::TableName;
#[cfg(doc)]
use crate::db::schema::Schema;
use crate::db::{Condition, Expr, IntoExpr, SqlSafeStr, SqlStr};
use crate::str::Str as _;

/// The columns, indexes, and constraints of a table that [`Schema::create`] creates, or the changes
/// that [`Schema::alter`] makes to a table.
///
/// Each column method returns the new column, so you may chain modifiers onto it.
///
/// ```no_run
/// # async fn example(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
/// use laravel::db::col;
///
/// tx.schema().create("posts", |table| {
///     table.id();
///     table.foreign_id("user_id").constrained().cascade_on_delete();
///     table.string("title");
///     table.text("body").nullable();
///     table.integer("votes").unsigned().default(0);
///     table.timestamps();
///
///     table.index(["user_id", "created_at"]);
///     table.check("posts_votes_check", col("votes").ge(0));
/// }).await?;
/// # Ok(()) }
/// ```
#[derive(Clone, Debug)]
pub struct Blueprint {
    pub(crate) table: TableName,
    pub(crate) columns: Vec<ColumnDefinition>,
    pub(crate) commands: Vec<Command>,
    pub(crate) options: TableOptions,
    /// The connection's time precision, which time columns keep unless they set their own.
    time_precision: u8,
}

/// Options that apply to the table itself.
#[derive(Clone, Debug, Default)]
pub(crate) struct TableOptions {
    pub(crate) temporary: bool,
    pub(crate) engine: Option<String>,
    pub(crate) charset: Option<String>,
    pub(crate) collation: Option<String>,
    pub(crate) comment: Option<String>,
}

/// A change to the table other than adding or changing a column, in the order the closure made it.
#[derive(Clone, Debug)]
pub(crate) enum Command {
    Index(IndexDefinition),
    Foreign(ForeignKeyDefinition),
    Check { name: String, condition: Condition },
    DropColumns(DropColumns),
    RenameColumn { from: String, to: String },
    DropPrimary,
    DropIndex { kind: IndexKind, name: String },
    DropForeign(String),
    DropCheck(String),
    RenameIndex { from: String, to: String },
}

impl Blueprint {
    pub(crate) fn new(table: TableName, time_precision: u8) -> Self {
        Self {
            table,
            columns: Vec::new(),
            commands: Vec::new(),
            options: TableOptions::default(),
            time_precision,
        }
    }

    /// This blueprint with the indexes and foreign keys its columns declare as commands, ahead of
    /// the other commands, so later commands such as `rename_index` find them.
    pub(crate) fn with_column_constraints(mut self) -> Self {
        let mut commands = Vec::new();
        for column in &mut self.columns {
            for kind in std::mem::take(&mut column.indexes) {
                commands.push(Command::Index(IndexDefinition::new(kind, vec![column.name.clone()])));
            }
            commands.extend(column.foreign.take().map(Command::Foreign));
        }
        commands.append(&mut self.commands);
        self.commands = commands;
        self
    }

    fn column(&mut self, name: impl Into<String>, kind: Type) -> &mut ColumnDefinition {
        self.columns.push_mut(ColumnDefinition::new(name.into(), kind))
    }

    fn integer_column(&mut self, name: impl Into<String>, size: IntegerSize) -> &mut ColumnDefinition {
        self.column(name, Type::integer(size))
    }

    fn increments_column(&mut self, name: impl Into<String>, size: IntegerSize) -> &mut ColumnDefinition {
        let column = self.integer_column(name, size).unsigned();
        column.auto_increment();
        column
    }

    /// Add an auto-incrementing `id` column that is the table's primary key, as an unsigned big
    /// integer.
    pub fn id(&mut self) -> &mut ColumnDefinition {
        self.big_increments("id")
    }

    /// Add an auto-incrementing unsigned integer column that is the primary key.
    pub fn increments(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.increments_column(name, IntegerSize::Integer)
    }

    /// Add an auto-incrementing unsigned big integer column that is the primary key.
    pub fn big_increments(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.increments_column(name, IntegerSize::Big)
    }

    /// Add an auto-incrementing unsigned medium integer column that is the primary key.
    pub fn medium_increments(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.increments_column(name, IntegerSize::Medium)
    }

    /// Add an auto-incrementing unsigned small integer column that is the primary key.
    pub fn small_increments(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.increments_column(name, IntegerSize::Small)
    }

    /// Add an auto-incrementing unsigned tiny integer column that is the primary key.
    pub fn tiny_increments(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.increments_column(name, IntegerSize::Tiny)
    }

    /// Add a 32-bit integer column.
    pub fn integer(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.integer_column(name, IntegerSize::Integer)
    }

    /// Add a 64-bit integer column.
    pub fn big_integer(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.integer_column(name, IntegerSize::Big)
    }

    /// Add a medium integer column, which is 24 bits on MySQL and MariaDB and 32 bits on other
    /// databases.
    pub fn medium_integer(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.integer_column(name, IntegerSize::Medium)
    }

    /// Add a 16-bit integer column.
    pub fn small_integer(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.integer_column(name, IntegerSize::Small)
    }

    /// Add a tiny integer column, which is 8 bits on MySQL and MariaDB, 16 bits on PostgreSQL, and
    /// `integer` on SQLite.
    pub fn tiny_integer(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.integer_column(name, IntegerSize::Tiny)
    }

    /// Add a float column with 53 bits of precision, which every database stores as a double.
    ///
    /// For a single-precision float on PostgreSQL, MySQL, and MariaDB, set 24 bits or fewer with
    /// [`ColumnDefinition::precision`].
    pub fn float(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(name, Type::Float(53))
    }

    /// Add a double-precision float column.
    pub fn double(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(name, Type::Double)
    }

    /// Add an exact decimal column with `total` digits, of which `places` digits come after the
    /// decimal point.
    pub fn decimal(&mut self, name: impl Into<String>, total: u8, places: u8) -> &mut ColumnDefinition {
        self.column(name, Type::Decimal { total, places })
    }

    /// Add a boolean column. MySQL, MariaDB, and SQLite store it as `tinyint(1)`.
    pub fn boolean(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(name, Type::Boolean)
    }

    /// Add a fixed-length text column of 255 characters. Set another length with
    /// [`ColumnDefinition::length`].
    pub fn char(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(name, Type::Char(255))
    }

    /// Add a text column of up to 255 characters, as `varchar(255)`. Set another length with
    /// [`ColumnDefinition::length`].
    pub fn string(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(name, Type::String(255))
    }

    /// Add a text column that holds up to 255 bytes on MySQL and MariaDB, and that is `text` on
    /// other databases.
    pub fn tiny_text(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(name, Type::Text(TextSize::Tiny))
    }

    /// Add a text column that holds up to 64 KiB on MySQL and MariaDB, and unlimited text on other
    /// databases.
    pub fn text(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(name, Type::Text(TextSize::Text))
    }

    /// Add a text column that holds up to 16 MiB on MySQL and MariaDB, and unlimited text on other
    /// databases.
    pub fn medium_text(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(name, Type::Text(TextSize::Medium))
    }

    /// Add a text column that holds up to 4 GiB on MySQL and MariaDB, and unlimited text on other
    /// databases.
    pub fn long_text(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(name, Type::Text(TextSize::Long))
    }

    /// Add a text column whose value must be one of `values`. It is an `enum` on MySQL and
    /// MariaDB, and a `varchar` with a check constraint on other databases.
    pub fn enumeration(&mut self, name: impl Into<String>, values: impl IntoColumns) -> &mut ColumnDefinition {
        self.column(name, Type::Enum(values.into_columns()))
    }

    /// Add a MySQL or MariaDB `set` column, which holds any combination of `values`. On other
    /// databases, the change fails.
    pub fn set(&mut self, name: impl Into<String>, values: impl IntoColumns) -> &mut ColumnDefinition {
        self.column(name, Type::Set(values.into_columns()))
    }

    /// Add a JSON column, which is `json` on PostgreSQL, MySQL, and MariaDB, and `text` on SQLite.
    pub fn json(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(name, Type::Json)
    }

    /// Add a binary JSON column, which is `jsonb` on PostgreSQL and the same as [`Self::json`] on
    /// other databases.
    pub fn jsonb(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(name, Type::Jsonb)
    }

    /// Add a calendar date column.
    pub fn date(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(name, Type::Date)
    }

    /// Add a date and time column for a wall-clock time without a time zone, such as a
    /// [`civil::DateTime`](crate::time::civil::DateTime). For a moment in time, use
    /// [`Self::timestamp`].
    ///
    /// The column keeps the connection's
    /// [`time_precision`](crate::config::database::ConnectionConfig::time_precision), which is
    /// microseconds by default. Set another precision with [`ColumnDefinition::precision`].
    pub fn date_time(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(
            name,
            Type::DateTime {
                precision: self.time_precision,
            },
        )
    }

    /// Add a time of day column, which keeps the connection's time precision.
    pub fn time(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(
            name,
            Type::Time {
                precision: self.time_precision,
                time_zone: false,
            },
        )
    }

    /// Add a time of day column with a time zone on PostgreSQL, where a value reads as its time in
    /// UTC. On other databases, it is the same as [`Self::time`].
    pub fn time_tz(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(
            name,
            Type::Time {
                precision: self.time_precision,
                time_zone: true,
            },
        )
    }

    /// Add a timestamp column, for a moment in time such as a [`Timestamp`](crate::time::Timestamp).
    /// It keeps the connection's time precision.
    ///
    /// It is `timestamp without time zone` on PostgreSQL, and `datetime` on MySQL and MariaDB, whose
    /// `timestamp` type ends in 2038 and converts values through the session's time zone, and on
    /// SQLite. Laravel writes times to them in UTC and reads them back in UTC.
    pub fn timestamp(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(
            name,
            Type::Timestamp {
                precision: self.time_precision,
                time_zone: false,
            },
        )
    }

    /// Add a timestamp column with a time zone, which is `timestamp with time zone` on PostgreSQL,
    /// such as for a table that another application also uses. On other databases, it is the same
    /// as [`Self::timestamp`].
    pub fn timestamp_tz(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(
            name,
            Type::Timestamp {
                precision: self.time_precision,
                time_zone: true,
            },
        )
    }

    /// Add nullable `created_at` and `updated_at` timestamp columns, which keep the connection's
    /// time precision.
    ///
    /// ```no_run
    /// # async fn example(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    /// tx.schema().create("events", |table| {
    ///     table.id();
    ///     table.timestamps().precision(3);
    /// }).await?;
    /// # Ok(()) }
    /// ```
    pub fn timestamps(&mut self) -> Timestamps<'_> {
        let start = self.columns.len();
        self.timestamp("created_at").nullable();
        self.timestamp("updated_at").nullable();
        Timestamps {
            columns: &mut self.columns[start..],
        }
    }

    /// Add nullable `created_at` and `updated_at` columns, as [`Self::timestamps`] does, with the
    /// type of [`Self::timestamp_tz`].
    pub fn timestamps_tz(&mut self) -> Timestamps<'_> {
        let start = self.columns.len();
        self.timestamp_tz("created_at").nullable();
        self.timestamp_tz("updated_at").nullable();
        Timestamps {
            columns: &mut self.columns[start..],
        }
    }

    /// Add a nullable `deleted_at` timestamp column, for models that mark a row as deleted by
    /// setting the column instead of deleting the row.
    pub fn soft_deletes(&mut self) -> &mut ColumnDefinition {
        self.timestamp("deleted_at").nullable()
    }

    /// Add a nullable `deleted_at` column, as [`Self::soft_deletes`] does, with the type of
    /// [`Self::timestamp_tz`].
    pub fn soft_deletes_tz(&mut self) -> &mut ColumnDefinition {
        self.timestamp_tz("deleted_at").nullable()
    }

    /// Add a year column, which is `year` on MySQL and MariaDB and an integer on other databases.
    pub fn year(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(name, Type::Year)
    }

    /// Add a binary data column, which is `blob` on MySQL, MariaDB, and SQLite, and `bytea` on
    /// PostgreSQL.
    ///
    /// If you set a [`length`](ColumnDefinition::length), MySQL and MariaDB store up to that many
    /// bytes as `varbinary`. Add [`fixed`](ColumnDefinition::fixed) to store exactly that many bytes
    /// as `binary`.
    pub fn binary(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(
            name,
            Type::Binary {
                length: None,
                fixed: false,
            },
        )
    }

    /// Add a UUID column, which is `uuid` on PostgreSQL and MariaDB, `char(36)` on MySQL, and text
    /// on SQLite.
    pub fn uuid(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(name, Type::Uuid)
    }

    /// Add a ULID column, which is `char(26)`, `varchar(26)` on PostgreSQL, or text on SQLite.
    pub fn ulid(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(name, Type::Ulid)
    }

    /// Add an unsigned big integer column that holds a key of another table. Add the foreign key
    /// constraint with [`ColumnDefinition::constrained`] or [`ColumnDefinition::references`].
    pub fn foreign_id(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.big_integer(name).unsigned()
    }

    /// Add a UUID column that holds a key of another table.
    pub fn foreign_uuid(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.uuid(name)
    }

    /// Add a ULID column that holds a key of another table.
    pub fn foreign_ulid(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.ulid(name)
    }

    /// Add an IPv4 or IPv6 address column, `inet` on PostgreSQL and text elsewhere. An
    /// [`IpAddr`](std::net::IpAddr) reads and writes the column on every database.
    pub fn ip_address(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(name, Type::IpAddress)
    }

    /// Add a column for a MAC address, as `varchar(17)` text.
    pub fn mac_address(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(name, Type::MacAddress)
    }

    /// Add a geometry column. PostgreSQL needs the PostGIS extension.
    pub fn geometry(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(name, Type::Geometry)
    }

    /// Add a geography column, which holds a point, line, or shape on the earth in WGS 84
    /// coordinates. PostgreSQL needs the PostGIS extension.
    pub fn geography(&mut self, name: impl Into<String>) -> &mut ColumnDefinition {
        self.column(name, Type::Geography)
    }

    /// Add a vector column that holds an embedding of `dimensions` floats.
    ///
    /// Vector columns work on PostgreSQL with the pgvector extension and on MariaDB 11.7 or later.
    /// Calling [`ColumnDefinition::index`] on the column adds a vector index.
    pub fn vector(&mut self, name: impl Into<String>, dimensions: u32) -> &mut ColumnDefinition {
        self.column(name, Type::Vector(dimensions))
    }

    /// Add a column whose type is the SQL in `definition`, such as `ltree` or `numrange`, for a type
    /// that has no method of its own.
    ///
    /// Laravel writes `definition` into the statement as is, so it takes a string literal. Wrap SQL you
    /// build at runtime in [`AssertSqlSafe`](crate::db::AssertSqlSafe).
    ///
    /// ```no_run
    /// # async fn example(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    /// tx.schema().create("categories", |table| {
    ///     table.id();
    ///     table.raw_column("path", "ltree").unique();
    /// }).await?;
    /// # Ok(()) }
    /// ```
    pub fn raw_column(&mut self, name: impl Into<String>, definition: impl SqlSafeStr) -> &mut ColumnDefinition {
        self.column(name, Type::Raw(definition.into_sql_str()))
    }

    /// Add `{name}_type` and `{name}_id` columns, and an index on both, for a reference to a row of
    /// any of several tables.
    pub fn morphs(&mut self, name: &str) {
        self.morph_columns(name, Self::foreign_id, false);
    }

    /// Add the same columns as [`Self::morphs`], but nullable.
    pub fn nullable_morphs(&mut self, name: &str) {
        self.morph_columns(name, Self::foreign_id, true);
    }

    /// Add the same columns as [`Self::morphs`], with a UUID key.
    pub fn uuid_morphs(&mut self, name: &str) {
        self.morph_columns(name, Self::uuid, false);
    }

    /// Add the same columns as [`Self::uuid_morphs`], but nullable.
    pub fn nullable_uuid_morphs(&mut self, name: &str) {
        self.morph_columns(name, Self::uuid, true);
    }

    /// Add the same columns as [`Self::morphs`], with a ULID key.
    pub fn ulid_morphs(&mut self, name: &str) {
        self.morph_columns(name, Self::ulid, false);
    }

    /// Add the same columns as [`Self::ulid_morphs`], but nullable.
    pub fn nullable_ulid_morphs(&mut self, name: &str) {
        self.morph_columns(name, Self::ulid, true);
    }

    fn morph_columns(&mut self, name: &str, key: fn(&mut Self, String) -> &mut ColumnDefinition, nullable: bool) {
        self.string(format!("{name}_type")).nullable = nullable;
        key(self, format!("{name}_id")).nullable = nullable;
        self.index([format!("{name}_type"), format!("{name}_id")]);
    }

    /// Add a nullable `remember_token` column of 100 characters, for "remember me" logins.
    pub fn remember_token(&mut self) -> &mut ColumnDefinition {
        self.string("remember_token").length(100).nullable()
    }

    fn push_index(&mut self, kind: IndexKind, columns: Vec<String>) -> &mut IndexDefinition {
        match self
            .commands
            .push_mut(Command::Index(IndexDefinition::new(kind, columns)))
        {
            Command::Index(index) => index,
            _ => unreachable!("an index was just added"),
        }
    }

    /// Make `columns` the primary key.
    pub fn primary(&mut self, columns: impl IntoColumns) -> &mut IndexDefinition {
        self.push_index(IndexKind::Primary, columns.into_columns())
    }

    /// Add a unique index on `columns`. Unless you name it, the index is named
    /// `{table}_{columns}_unique`.
    pub fn unique(&mut self, columns: impl IntoColumns) -> &mut IndexDefinition {
        self.push_index(IndexKind::Unique, columns.into_columns())
    }

    /// Add an index on `columns`. Unless you name it, the index is named `{table}_{columns}_index`.
    pub fn index(&mut self, columns: impl IntoColumns) -> &mut IndexDefinition {
        self.push_index(IndexKind::Index, columns.into_columns())
    }

    /// Add a full-text index on `columns` for [`db::search`](crate::db::search), on PostgreSQL,
    /// MySQL, and MariaDB. On PostgreSQL, the index covers the same expression that the search
    /// compiles to.
    pub fn full_text(&mut self, columns: impl IntoColumns) -> &mut IndexDefinition {
        self.push_index(IndexKind::FullText, columns.into_columns())
    }

    /// Add a spatial index on a geometry or geography column. SQLite has no spatial indexes.
    pub fn spatial_index(&mut self, columns: impl IntoColumns) -> &mut IndexDefinition {
        self.push_index(IndexKind::Spatial, columns.into_columns())
    }

    /// Add a cosine-distance index on a vector column, for [`Expr::cosine_distance`]. The index
    /// works on PostgreSQL with pgvector, as an HNSW index, and on MariaDB 11.7 or later.
    pub fn vector_index(&mut self, column: impl Into<String>) -> &mut IndexDefinition {
        self.push_index(IndexKind::Vector, vec![column.into()])
    }

    /// Add a foreign key on `columns`. Name the table and columns it references with
    /// [`ForeignColumns::references`]. For a foreign key on a single column, use
    /// [`ColumnDefinition::constrained`] instead.
    ///
    /// ```no_run
    /// # async fn example(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    /// tx.schema().create("line_items", |table| {
    ///     table.string("order_number");
    ///     table.integer("line");
    ///     table.foreign(["order_number"]).references("orders", ["number"]).cascade_on_delete();
    /// }).await?;
    /// # Ok(()) }
    /// ```
    pub fn foreign(&mut self, columns: impl IntoColumns) -> ForeignColumns<'_> {
        ForeignColumns {
            blueprint: self,
            columns: columns.into_columns(),
        }
    }

    /// Add a check constraint named `name`, which every row must meet. The condition is an
    /// expression, such as `col("price").ge(0)`, and its values become SQL literals.
    pub fn check(&mut self, name: impl Into<String>, condition: impl Into<Condition>) {
        self.commands.push(Command::Check {
            name: name.into(),
            condition: condition.into(),
        });
    }

    /// Create the table as a temporary table, which only this database session sees and which the
    /// database drops when the session ends.
    pub const fn temporary(&mut self) {
        self.options.temporary = true;
    }

    /// Set the table's MySQL or MariaDB storage engine, such as `InnoDB`.
    pub fn engine(&mut self, engine: impl Into<String>) {
        self.options.engine = Some(engine.into());
    }

    /// Set the MySQL or MariaDB default character set for the table's text columns.
    pub fn charset(&mut self, charset: impl Into<String>) {
        self.options.charset = Some(charset.into());
    }

    /// Set the MySQL or MariaDB default collation for the table's text columns.
    pub fn collation(&mut self, collation: impl Into<String>) {
        self.options.collation = Some(collation.into());
    }

    /// Set a comment on the table, on PostgreSQL, MySQL, and MariaDB.
    pub fn comment(&mut self, comment: impl Into<String>) {
        self.options.comment = Some(comment.into());
    }

    /// Drop one or more columns, and the indexes on them.
    pub fn drop_column(&mut self, columns: impl IntoColumns) -> &mut DropColumns {
        match self.commands.push_mut(Command::DropColumns(DropColumns {
            columns: columns.into_columns(),
            instant: false,
            lock: None,
        })) {
            Command::DropColumns(drop) => drop,
            _ => unreachable!("a drop was just added"),
        }
    }

    /// Rename a column.
    pub fn rename_column(&mut self, from: impl Into<String>, to: impl Into<String>) {
        self.commands.push(Command::RenameColumn {
            from: from.into(),
            to: to.into(),
        });
    }

    /// Drop the `created_at` and `updated_at` columns.
    pub fn drop_timestamps(&mut self) {
        self.drop_column(["created_at", "updated_at"]);
    }

    /// Drop the `deleted_at` column.
    pub fn drop_soft_deletes(&mut self) {
        self.drop_column("deleted_at");
    }

    /// Drop the `remember_token` column.
    pub fn drop_remember_token(&mut self) {
        self.drop_column("remember_token");
    }

    /// Drop the `{name}_type` and `{name}_id` columns of [`Self::morphs`] and their index.
    pub fn drop_morphs(&mut self, name: &str) {
        let columns = [format!("{name}_type"), format!("{name}_id")];
        self.drop_index(&columns);
        self.drop_column(columns);
    }

    /// On MySQL and MariaDB, place the columns that the `columns` closure adds after `column`, in
    /// the order that the closure adds them. A column that sets its own position keeps that
    /// position.
    ///
    /// ```no_run
    /// # async fn example(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    /// tx.schema().alter("users", |table| {
    ///     table.after("password", |table| {
    ///         table.string("address_line1");
    ///         table.string("address_line2").nullable();
    ///         table.string("city");
    ///     });
    /// }).await?;
    /// # Ok(()) }
    /// ```
    pub fn after(&mut self, column: impl Into<String>, columns: impl FnOnce(&mut Self)) {
        let start = self.columns.len();
        columns(self);
        let mut previous = column.into();
        for column in &mut self.columns[start..] {
            let previous = std::mem::replace(&mut previous, column.name.clone());
            column.position.get_or_insert(Position::After(previous));
        }
    }

    /// Drop the primary key.
    pub fn drop_primary(&mut self) {
        self.commands.push(Command::DropPrimary);
    }

    fn drop_index_of(&mut self, kind: IndexKind, index: impl IntoIndexName) {
        let name = index.into_index().name(&self.table.to_string(), kind.suffix());
        self.commands.push(Command::DropIndex { kind, name });
    }

    /// Drop a unique index by its name, or by its columns, which give the index its conventional
    /// name.
    pub fn drop_unique(&mut self, index: impl IntoIndexName) {
        self.drop_index_of(IndexKind::Unique, index);
    }

    /// Drop an index by its name, such as `"posts_slug_index"`, or by its columns, such as
    /// `["slug"]`.
    pub fn drop_index(&mut self, index: impl IntoIndexName) {
        self.drop_index_of(IndexKind::Index, index);
    }

    /// Drop a full-text index by its name or by its columns.
    pub fn drop_full_text(&mut self, index: impl IntoIndexName) {
        self.drop_index_of(IndexKind::FullText, index);
    }

    /// Drop a spatial index by its name or by its columns.
    pub fn drop_spatial_index(&mut self, index: impl IntoIndexName) {
        self.drop_index_of(IndexKind::Spatial, index);
    }

    /// Drop a vector index by its name or by its column.
    pub fn drop_vector_index(&mut self, index: impl IntoIndexName) {
        self.drop_index_of(IndexKind::Vector, index);
    }

    /// Drop a foreign key by its name, or by its columns, which give the foreign key the name
    /// `{table}_{columns}_foreign`.
    pub fn drop_foreign(&mut self, index: impl IntoIndexName) {
        let name = index.into_index().name(&self.table.to_string(), "foreign");
        self.commands.push(Command::DropForeign(name));
    }

    /// Drop the foreign key that [`ColumnDefinition::constrained`] added on `column`, using its
    /// conventional name, and then drop the column.
    ///
    /// ```no_run
    /// # async fn example(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    /// tx.schema().alter("posts", |table| {
    ///     table.drop_constrained_foreign_id("user_id");
    /// }).await?;
    /// # Ok(()) }
    /// ```
    pub fn drop_constrained_foreign_id(&mut self, column: impl Into<String>) -> &mut DropColumns {
        let column = column.into();
        self.drop_foreign([column.as_str()]);
        self.drop_column(column)
    }

    /// Drop a check constraint by its name.
    pub fn drop_check(&mut self, name: impl Into<String>) {
        self.commands.push(Command::DropCheck(name.into()));
    }

    /// Rename an index.
    pub fn rename_index(&mut self, from: impl Into<String>, to: impl Into<String>) {
        self.commands.push(Command::RenameIndex {
            from: from.into(),
            to: to.into(),
        });
    }
}

/// The conventional name of an index on `columns`: `{table}_{columns}_{suffix}`, lowercase, with
/// `.` and `-` replaced by `_`.
pub(crate) fn index_name(table: &str, columns: &[String], suffix: &str) -> String {
    format!("{table}_{}_{suffix}", columns.join("_"))
        .to_lowercase()
        .replace(['-', '.'], "_")
}

/// The `created_at` and `updated_at` columns that [`Blueprint::timestamps`] adds.
#[derive(Debug)]
pub struct Timestamps<'b> {
    columns: &'b mut [ColumnDefinition],
}

impl Timestamps<'_> {
    /// Set the number of fractional digits of seconds that both columns keep, such as 6 for
    /// microseconds.
    pub fn precision(&mut self, precision: u8) -> &mut Self {
        for column in &mut *self.columns {
            column.precision(precision);
        }
        self
    }
}

/// One column that a blueprint adds, or changes with [`Self::change`]. Each modifier returns the
/// column, so you may chain modifiers.
#[derive(Clone, Debug)]
pub struct ColumnDefinition {
    pub(crate) name: String,
    pub(crate) kind: Type,
    pub(crate) nullable: bool,
    pub(crate) value: Option<ColumnValue>,
    pub(crate) on_update_current: bool,
    pub(crate) comment: Option<String>,
    pub(crate) charset: Option<String>,
    pub(crate) collation: Option<String>,
    pub(crate) position: Option<Position>,
    pub(crate) invisible: bool,
    pub(crate) starting_value: Option<u64>,
    pub(crate) change: bool,
    pub(crate) using: Option<Expr>,
    pub(crate) instant: bool,
    pub(crate) lock: Option<Lock>,
    pub(crate) indexes: Vec<IndexKind>,
    pub(crate) foreign: Option<ForeignKeyDefinition>,
    /// A modifier that doesn't apply to the column's type, reported when the change runs.
    pub(crate) misuse: Option<String>,
}

/// What a column holds when an insert doesn't set it, or the expression that computes it. A column
/// has at most one.
#[derive(Clone, Debug)]
pub(crate) enum ColumnValue {
    Default(Expr),
    CurrentTimestamp,
    Stored(Expr),
    Virtual(Expr),
}

#[derive(Clone, Debug)]
pub(crate) enum Position {
    First,
    After(String),
}

impl ColumnDefinition {
    const fn new(name: String, kind: Type) -> Self {
        Self {
            name,
            kind,
            nullable: false,
            value: None,
            on_update_current: false,
            comment: None,
            charset: None,
            collation: None,
            position: None,
            invisible: false,
            starting_value: None,
            change: false,
            using: None,
            instant: false,
            lock: None,
            indexes: Vec::new(),
            foreign: None,
            misuse: None,
        }
    }

    fn misused(&mut self, modifier: &str) -> &mut Self {
        if self.misuse.is_none() {
            self.misuse = Some(format!(
                "`{modifier}` doesn't apply to the {} column `{}`",
                self.kind.name(),
                self.name
            ));
        }
        self
    }

    /// Allow NULL in the column.
    pub const fn nullable(&mut self) -> &mut Self {
        self.nullable = true;
        self
    }

    /// Set the value that the column takes when an insert doesn't set it.
    ///
    /// A plain value, such as `0` or `"draft"`, becomes a literal default. An expression, such as
    /// `db::raw!("lower('ABC')")`, becomes an expression default.
    ///
    /// ```no_run
    /// # async fn example(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    /// use laravel::db;
    ///
    /// tx.schema().create("flights", |table| {
    ///     table.string("status").default("scheduled");
    ///     table.integer("seats").default(180);
    ///     table.json("movies").default("[]");
    ///     table.string("code").default(db::raw!("lower('ABC')"));
    /// }).await?;
    /// # Ok(()) }
    /// ```
    pub fn default(&mut self, value: impl IntoExpr) -> &mut Self {
        self.value = Some(ColumnValue::Default(value.into_expr()));
        self
    }

    /// Default a date or time column to the current time when an insert doesn't set it.
    pub fn use_current(&mut self) -> &mut Self {
        if !self.kind.is_temporal() {
            return self.misused("use_current");
        }
        self.value = Some(ColumnValue::CurrentTimestamp);
        self
    }

    /// On MySQL and MariaDB, set a timestamp column to the current time whenever its row changes.
    pub fn use_current_on_update(&mut self) -> &mut Self {
        if !self.kind.is_temporal() {
            return self.misused("use_current_on_update");
        }
        self.on_update_current = true;
        self
    }

    /// Compute the column's value from `expr`, such as `col("price") * col("quantity")`, and store
    /// it in each row.
    pub fn stored_as(&mut self, expr: impl IntoExpr) -> &mut Self {
        self.value = Some(ColumnValue::Stored(expr.into_expr()));
        self
    }

    /// Compute the column's value from `expr` each time the column is read. PostgreSQL supports
    /// virtual columns from version 18.
    pub fn virtual_as(&mut self, expr: impl IntoExpr) -> &mut Self {
        self.value = Some(ColumnValue::Virtual(expr.into_expr()));
        self
    }

    /// Make an integer column unsigned on MySQL and MariaDB. Other databases have no unsigned
    /// integers.
    pub fn unsigned(&mut self) -> &mut Self {
        match &mut self.kind {
            Type::Integer { unsigned, .. } => *unsigned = true,
            _ => return self.misused("unsigned"),
        }
        self
    }

    /// Make an integer column auto-incrementing, which also makes it the primary key.
    pub fn auto_increment(&mut self) -> &mut Self {
        match &mut self.kind {
            Type::Integer { auto_increment, .. } => *auto_increment = true,
            _ => return self.misused("auto_increment"),
        }
        self
    }

    /// Set the first value of an auto-incrementing column, on PostgreSQL, MySQL, and MariaDB.
    pub const fn starting_value(&mut self, value: u64) -> &mut Self {
        self.starting_value = Some(value);
        self
    }

    /// Set the length of a `string`, `char`, or `binary` column.
    pub fn length(&mut self, length: u32) -> &mut Self {
        match &mut self.kind {
            Type::String(current) | Type::Char(current) => *current = length,
            Type::Binary { length: current, .. } => *current = Some(length),
            _ => return self.misused("length"),
        }
        self
    }

    /// On MySQL and MariaDB, store exactly [`length`](Self::length) bytes of a binary column in
    /// every row, as `binary`, such as 16 bytes for a UUID.
    ///
    /// ```no_run
    /// # async fn example(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    /// tx.schema().create("devices", |table| {
    ///     table.binary("uuid").length(16).fixed();
    /// }).await?;
    /// # Ok(()) }
    /// ```
    pub fn fixed(&mut self) -> &mut Self {
        match &mut self.kind {
            Type::Binary { fixed, .. } => *fixed = true,
            _ => return self.misused("fixed"),
        }
        self
    }

    /// Set the number of fractional digits of seconds that a date and time, time, or timestamp
    /// column keeps, up to 6. On a float column, set the number of bits of its mantissa instead.
    pub fn precision(&mut self, digits: u8) -> &mut Self {
        match &mut self.kind {
            Type::DateTime { precision } | Type::Time { precision, .. } | Type::Timestamp { precision, .. } => {
                *precision = digits;
            }
            Type::Float(precision) => *precision = digits,
            _ => return self.misused("precision"),
        }
        self
    }

    /// Set a comment on the column, on PostgreSQL, MySQL, and MariaDB.
    pub fn comment(&mut self, comment: impl Into<String>) -> &mut Self {
        self.comment = Some(comment.into());
        self
    }

    /// Set the MySQL or MariaDB character set of a text column.
    pub fn charset(&mut self, charset: impl Into<String>) -> &mut Self {
        self.charset = Some(charset.into());
        self
    }

    /// Set the collation of a text column, such as `utf8mb4_bin` on MySQL or `C` on PostgreSQL.
    pub fn collation(&mut self, collation: impl Into<String>) -> &mut Self {
        self.collation = Some(collation.into());
        self
    }

    /// On MySQL and MariaDB, place the column after `column`.
    pub fn after(&mut self, column: impl Into<String>) -> &mut Self {
        self.position = Some(Position::After(column.into()));
        self
    }

    /// On MySQL and MariaDB, place the column first.
    pub fn first(&mut self) -> &mut Self {
        self.position = Some(Position::First);
        self
    }

    /// On MySQL and MariaDB, add or change the column with `algorithm=instant`, which changes only
    /// the table's metadata and doesn't copy the table.
    ///
    /// If the change can't run instantly, the statement fails instead of copying the table. Other
    /// databases ignore this setting.
    ///
    /// ```no_run
    /// # async fn example(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    /// tx.schema().alter("users", |table| {
    ///     table.string("nickname").nullable().instant();
    /// }).await?;
    /// # Ok(()) }
    /// ```
    pub const fn instant(&mut self) -> &mut Self {
        self.instant = true;
        self
    }

    /// On MySQL and MariaDB, set the strongest [`Lock`] that the statement that adds or
    /// changes the column may take. Other databases ignore this setting.
    pub const fn lock(&mut self, lock: Lock) -> &mut Self {
        self.lock = Some(lock);
        self
    }

    /// On MySQL and MariaDB, leave the column out of `select *`.
    pub const fn invisible(&mut self) -> &mut Self {
        self.invisible = true;
        self
    }

    /// Make this column the primary key.
    pub fn primary(&mut self) -> &mut Self {
        self.indexes.push(IndexKind::Primary);
        self
    }

    /// Add a unique index on this column.
    pub fn unique(&mut self) -> &mut Self {
        self.indexes.push(IndexKind::Unique);
        self
    }

    /// Add an index on this column. On a vector column, the index is a vector index.
    pub fn index(&mut self) -> &mut Self {
        let kind = match self.kind {
            Type::Vector(_) => IndexKind::Vector,
            _ => IndexKind::Index,
        };
        self.indexes.push(kind);
        self
    }

    /// Add a full-text index on this column.
    pub fn full_text(&mut self) -> &mut Self {
        self.indexes.push(IndexKind::FullText);
        self
    }

    /// Add a spatial index on this column.
    pub fn spatial_index(&mut self) -> &mut Self {
        self.indexes.push(IndexKind::Spatial);
        self
    }

    /// In [`Schema::alter`], replace the existing column of this name with this definition.
    ///
    /// The new definition replaces the old one entirely, so list every modifier that the column
    /// should keep. The indexes on the column stay.
    ///
    /// ```no_run
    /// # async fn example(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    /// tx.schema().alter("users", |table| {
    ///     table.string("name").length(50).nullable().change();
    /// }).await?;
    /// # Ok(()) }
    /// ```
    pub const fn change(&mut self) -> &mut Self {
        self.change = true;
        self
    }

    /// On PostgreSQL, convert existing values with `expr` when [`Self::change`] changes the column's
    /// type, such as `db::raw!("birthday::date")`.
    pub fn using(&mut self, expr: impl IntoExpr) -> &mut Self {
        self.using = Some(expr.into_expr());
        self
    }

    /// Add a foreign key that references the `id` column of the table that this column's name
    /// points to. For example, `user_id` references `users`, and `author_id` references `authors`.
    pub fn constrained(&mut self) -> &mut ForeignKeyDefinition {
        let base = self.name.strip_suffix("_id").unwrap_or(&self.name);
        let table = base.plural();
        self.references(table)
    }

    /// Add a foreign key that references the `id` column of `table`.
    ///
    /// ```no_run
    /// # async fn example(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    /// tx.schema().create("posts", |table| {
    ///     table.foreign_id("author_id").nullable().references("users").null_on_delete();
    /// }).await?;
    /// # Ok(()) }
    /// ```
    pub fn references(&mut self, table: impl Into<String>) -> &mut ForeignKeyDefinition {
        let foreign = ForeignKeyDefinition::new(
            vec![self.name.clone()],
            TableName::parse(&table.into()),
            vec!["id".into()],
        );
        self.foreign.insert(foreign)
    }
}

/// A column type. Sizes and precisions are part of the type, so a modifier that sets one can't
/// apply to a type without it.
#[derive(Clone, Debug)]
pub(crate) enum Type {
    Char(u32),
    String(u32),
    Text(TextSize),
    Integer {
        size: IntegerSize,
        unsigned: bool,
        auto_increment: bool,
    },
    Float(u8),
    Double,
    Decimal {
        total: u8,
        places: u8,
    },
    Boolean,
    Enum(Vec<String>),
    Set(Vec<String>),
    Json,
    Jsonb,
    Date,
    DateTime {
        precision: u8,
    },
    Time {
        precision: u8,
        time_zone: bool,
    },
    Timestamp {
        precision: u8,
        time_zone: bool,
    },
    Year,
    Binary {
        length: Option<u32>,
        fixed: bool,
    },
    Uuid,
    Ulid,
    IpAddress,
    MacAddress,
    Geometry,
    Geography,
    Vector(u32),
    Raw(SqlStr),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TextSize {
    Tiny,
    Text,
    Medium,
    Long,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IntegerSize {
    Tiny,
    Small,
    Medium,
    Integer,
    Big,
}

impl Type {
    const fn integer(size: IntegerSize) -> Self {
        Self::Integer {
            size,
            unsigned: false,
            auto_increment: false,
        }
    }

    const fn is_temporal(&self) -> bool {
        matches!(
            self,
            Self::DateTime { .. } | Self::Timestamp { .. } | Self::Time { .. } | Self::Date
        )
    }

    /// The type's name in messages.
    pub(crate) const fn name(&self) -> &'static str {
        match self {
            Self::Char(_) => "char",
            Self::String(_) => "string",
            Self::Text(_) => "text",
            Self::Integer { .. } => "integer",
            Self::Float(_) => "float",
            Self::Double => "double",
            Self::Decimal { .. } => "decimal",
            Self::Boolean => "boolean",
            Self::Enum(_) => "enumeration",
            Self::Set(_) => "set",
            Self::Json => "json",
            Self::Jsonb => "jsonb",
            Self::Date => "date",
            Self::DateTime { .. } => "date_time",
            Self::Time { .. } => "time",
            Self::Timestamp { .. } => "timestamp",
            Self::Year => "year",
            Self::Binary { .. } => "binary",
            Self::Uuid => "uuid",
            Self::Ulid => "ulid",
            Self::IpAddress => "ip_address",
            Self::MacAddress => "mac_address",
            Self::Geometry => "geometry",
            Self::Geography => "geography",
            Self::Vector(_) => "vector",
            Self::Raw(_) => "raw",
        }
    }
}

/// An index or a primary key that one of [`Blueprint`]'s index methods adds.
#[derive(Clone, Debug)]
pub struct IndexDefinition {
    pub(crate) kind: IndexKind,
    pub(crate) columns: Vec<String>,
    pub(crate) name: Option<String>,
    pub(crate) language: Option<String>,
    pub(crate) algorithm: Option<String>,
    pub(crate) online: bool,
    pub(crate) lock: Option<Lock>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IndexKind {
    Primary,
    Unique,
    Index,
    FullText,
    Spatial,
    Vector,
}

impl IndexKind {
    /// The last word of the conventional name of an index of this kind.
    pub(crate) const fn suffix(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Unique => "unique",
            Self::Index => "index",
            Self::FullText => "fulltext",
            Self::Spatial => "spatialindex",
            Self::Vector => "vectorindex",
        }
    }
}

impl IndexDefinition {
    pub(crate) const fn new(kind: IndexKind, columns: Vec<String>) -> Self {
        Self {
            kind,
            columns,
            name: None,
            language: None,
            algorithm: None,
            online: false,
            lock: None,
        }
    }

    /// Name the index, instead of using the conventional name `{table}_{columns}_{kind}`.
    pub fn name(&mut self, name: impl Into<String>) -> &mut Self {
        self.name = Some(name.into());
        self
    }

    /// Set the PostgreSQL text search configuration of a full-text index. The default is `english`.
    ///
    /// Pass the same configuration to [`Search::language`](crate::db::Search::language) so that
    /// searches use the index.
    pub fn language(&mut self, language: impl Into<String>) -> &mut Self {
        self.language = Some(language.into());
        self
    }

    /// Set the index method of an [`index`](Blueprint::index), such as `gin` for a PostgreSQL
    /// `jsonb` column, or `hash` on MySQL and MariaDB. SQLite has one index method and ignores
    /// this setting.
    ///
    /// ```no_run
    /// # async fn example(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    /// tx.schema().alter("products", |table| {
    ///     table.index("attributes").algorithm("gin");
    /// }).await?;
    /// # Ok(()) }
    /// ```
    pub fn algorithm(&mut self, algorithm: impl Into<String>) -> &mut Self {
        self.algorithm = Some(algorithm.into());
        self
    }

    /// On PostgreSQL, build the index `concurrently`, so that writes to the table continue while
    /// the index builds.
    ///
    /// PostgreSQL can't build an index concurrently inside a transaction, so run the change on a
    /// connection, such as in a migration that takes `&Connection`. Other databases ignore this
    /// setting.
    ///
    /// ```no_run
    /// # async fn example(db: &laravel::db::Connection) -> laravel::Result<()> {
    /// db.schema().alter("users", |table| {
    ///     table.index("email").online();
    /// }).await?;
    /// # Ok(()) }
    /// ```
    pub const fn online(&mut self) -> &mut Self {
        self.online = true;
        self
    }

    /// On MySQL and MariaDB, set the strongest [`Lock`] that the statement that adds the
    /// index may take. Other databases ignore this setting.
    ///
    /// ```no_run
    /// # async fn example(db: &laravel::db::Connection) -> laravel::Result<()> {
    /// use laravel::db::schema::Lock;
    ///
    /// db.schema().alter("users", |table| {
    ///     table.index("last_seen_at").lock(Lock::None);
    /// }).await?;
    /// # Ok(()) }
    /// ```
    pub const fn lock(&mut self, lock: Lock) -> &mut Self {
        self.lock = Some(lock);
        self
    }
}

/// The columns of a foreign key that [`Blueprint::foreign`] starts. Call
/// [`references`](Self::references) to name the table and columns they reference.
#[derive(Debug)]
#[must_use = "a foreign key needs `references` to name the table it references"]
pub struct ForeignColumns<'b> {
    blueprint: &'b mut Blueprint,
    columns: Vec<String>,
}

impl<'b> ForeignColumns<'b> {
    /// Reference `columns` of `table`.
    pub fn references(self, table: impl Into<String>, columns: impl IntoColumns) -> &'b mut ForeignKeyDefinition {
        let foreign = ForeignKeyDefinition::new(self.columns, TableName::parse(&table.into()), columns.into_columns());
        match self.blueprint.commands.push_mut(Command::Foreign(foreign)) {
            Command::Foreign(foreign) => foreign,
            _ => unreachable!("a foreign key was just added"),
        }
    }
}

/// A foreign key. Unless you name it, the foreign key is named `{table}_{columns}_foreign`.
///
/// Its methods choose what happens to a row when the row it references is deleted or when the
/// referenced key changes.
#[derive(Clone, Debug)]
pub struct ForeignKeyDefinition {
    pub(crate) columns: Vec<String>,
    pub(crate) table: TableName,
    pub(crate) references: Vec<String>,
    pub(crate) name: Option<String>,
    pub(crate) on_delete: Option<ReferentialAction>,
    pub(crate) on_update: Option<ReferentialAction>,
    pub(crate) deferral: Option<Deferral>,
    pub(crate) lock: Option<Lock>,
}

/// The columns that [`Blueprint::drop_column`] drops.
#[derive(Clone, Debug)]
pub struct DropColumns {
    pub(crate) columns: Vec<String>,
    pub(crate) instant: bool,
    pub(crate) lock: Option<Lock>,
}

impl DropColumns {
    /// On MySQL and MariaDB, drop the columns with `algorithm=instant`, without copying the table.
    /// Other databases ignore this setting.
    ///
    /// ```no_run
    /// # async fn example(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    /// tx.schema().alter("users", |table| {
    ///     table.drop_column("legacy_flags").instant();
    /// }).await?;
    /// # Ok(()) }
    /// ```
    pub const fn instant(&mut self) -> &mut Self {
        self.instant = true;
        self
    }

    /// On MySQL and MariaDB, set the strongest [`Lock`] that the statement that drops the
    /// columns may take. Other databases ignore this setting.
    pub const fn lock(&mut self, lock: Lock) -> &mut Self {
        self.lock = Some(lock);
        self
    }
}

/// How much of a table a MySQL or MariaDB schema change may lock while it runs.
///
/// Unless you set a lock, the database picks the least locking it can. If the change needs a
/// stronger lock than the one you set, the statement fails.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Lock {
    /// Reads and writes continue during the change, as `lock=none`.
    None,
    /// Reads continue and writes wait during the change, as `lock=shared`.
    Shared,
    /// Reads and writes wait during the change, as `lock=exclusive`.
    Exclusive,
}

impl Lock {
    pub(crate) const fn sql(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Shared => "shared",
            Self::Exclusive => "exclusive",
        }
    }
}

/// When a deferrable foreign key checks its references.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Deferral {
    /// On each statement, unless the transaction runs `set constraints all deferred`.
    Deferrable,
    /// When the transaction commits.
    InitiallyDeferred,
}

/// What a foreign key does to a row when the row it references is deleted or its key changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReferentialAction {
    /// Delete the row, or change its key to match the new key.
    Cascade,
    /// Refuse the change.
    Restrict,
    /// Set the row's key to NULL.
    SetNull,
    /// Set the row's key to its default.
    SetDefault,
    /// Refuse the change when the statement ends, unless the statement has restored the reference
    /// by then.
    NoAction,
}

impl ReferentialAction {
    pub(crate) const fn sql(self) -> &'static str {
        match self {
            Self::Cascade => "cascade",
            Self::Restrict => "restrict",
            Self::SetNull => "set null",
            Self::SetDefault => "set default",
            Self::NoAction => "no action",
        }
    }

    /// Parse the action as a database reports it: a name such as `SET NULL`, or one of
    /// PostgreSQL's single-letter codes.
    pub(crate) fn parse(action: &str) -> Option<Self> {
        Some(match action.to_ascii_lowercase().as_str() {
            "cascade" | "c" => Self::Cascade,
            "restrict" | "r" => Self::Restrict,
            "set null" | "n" => Self::SetNull,
            "set default" | "d" => Self::SetDefault,
            "no action" | "a" => Self::NoAction,
            _ => return None,
        })
    }
}

impl ForeignKeyDefinition {
    const fn new(columns: Vec<String>, table: TableName, references: Vec<String>) -> Self {
        Self {
            columns,
            table,
            references,
            name: None,
            on_delete: None,
            on_update: None,
            deferral: None,
            lock: None,
        }
    }

    /// Name the constraint.
    pub fn name(&mut self, name: impl Into<String>) -> &mut Self {
        self.name = Some(name.into());
        self
    }

    /// Reference `column` instead of `id`.
    ///
    /// ```no_run
    /// # async fn example(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    /// tx.schema().create("posts", |table| {
    ///     table.foreign_uuid("author_uuid").references("users").column("uuid");
    /// }).await?;
    /// # Ok(()) }
    /// ```
    pub fn column(&mut self, column: impl Into<String>) -> &mut Self {
        self.references = vec![column.into()];
        self
    }

    /// Set what happens to this row when the row it references is deleted, such as
    /// [`ReferentialAction::SetDefault`]. Methods such as
    /// [`cascade_on_delete`](Self::cascade_on_delete) set the common actions.
    pub const fn on_delete(&mut self, action: ReferentialAction) -> &mut Self {
        self.on_delete = Some(action);
        self
    }

    /// Set what happens to this row when the key it references changes.
    pub const fn on_update(&mut self, action: ReferentialAction) -> &mut Self {
        self.on_update = Some(action);
        self
    }

    /// Delete this row when the row it references is deleted.
    pub const fn cascade_on_delete(&mut self) -> &mut Self {
        self.on_delete(ReferentialAction::Cascade)
    }

    /// Refuse to delete a row that this row references.
    pub const fn restrict_on_delete(&mut self) -> &mut Self {
        self.on_delete(ReferentialAction::Restrict)
    }

    /// Set this row's key to NULL when the row it references is deleted.
    pub const fn null_on_delete(&mut self) -> &mut Self {
        self.on_delete(ReferentialAction::SetNull)
    }

    /// Refuse to delete a referenced row, checking the reference at the end of the statement.
    pub const fn no_action_on_delete(&mut self) -> &mut Self {
        self.on_delete(ReferentialAction::NoAction)
    }

    /// Change this row's key when the key it references changes.
    pub const fn cascade_on_update(&mut self) -> &mut Self {
        self.on_update(ReferentialAction::Cascade)
    }

    /// Refuse to change a key that this row references.
    pub const fn restrict_on_update(&mut self) -> &mut Self {
        self.on_update(ReferentialAction::Restrict)
    }

    /// Set this row's key to NULL when the key it references changes.
    pub const fn null_on_update(&mut self) -> &mut Self {
        self.on_update(ReferentialAction::SetNull)
    }

    /// Refuse to change a referenced key, checking the reference at the end of the statement.
    pub const fn no_action_on_update(&mut self) -> &mut Self {
        self.on_update(ReferentialAction::NoAction)
    }

    /// Let a transaction defer this foreign key's checks until it commits, as
    /// [`without_foreign_key_constraints`](super::Schema::without_foreign_key_constraints) does on
    /// PostgreSQL. PostgreSQL and SQLite support deferred checks, and MySQL and MariaDB ignore this
    /// setting.
    pub const fn deferrable(&mut self) -> &mut Self {
        self.deferral = Some(Deferral::Deferrable);
        self
    }

    /// Check this foreign key's references when the transaction commits, so that a transaction may
    /// insert rows in any order. PostgreSQL and SQLite support deferred checks, and MySQL and
    /// MariaDB ignore this setting.
    ///
    /// ```no_run
    /// # async fn example(tx: &mut laravel::db::Transaction<'_>) -> laravel::Result<()> {
    /// tx.schema().alter("employees", |table| {
    ///     table.foreign_id("manager_id").references("employees").initially_deferred();
    /// }).await?;
    /// # Ok(()) }
    /// ```
    pub const fn initially_deferred(&mut self) -> &mut Self {
        self.deferral = Some(Deferral::InitiallyDeferred);
        self
    }

    /// On MySQL and MariaDB, set the strongest [`Lock`] that the statement that adds the
    /// foreign key may take. Other databases ignore this setting.
    pub const fn lock(&mut self, lock: Lock) -> &mut Self {
        self.lock = Some(lock);
        self
    }
}

/// One column name or several column names, as a string, or as an array, slice, or `Vec` of
/// strings.
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't name columns",
    label = "expected a column name or a list of them",
    note = "pass a name such as `\"email\"`, or a list such as `[\"user_id\", \"created_at\"]`"
)]
pub trait IntoColumns {
    /// Return the column names.
    fn into_columns(self) -> Vec<String>;
}

impl IntoColumns for &str {
    fn into_columns(self) -> Vec<String> {
        vec![self.to_owned()]
    }
}

impl IntoColumns for String {
    fn into_columns(self) -> Vec<String> {
        vec![self]
    }
}

impl<T: Into<String>, const N: usize> IntoColumns for [T; N] {
    fn into_columns(self) -> Vec<String> {
        self.into_iter().map(Into::into).collect()
    }
}

impl<T: Into<String>> IntoColumns for Vec<T> {
    fn into_columns(self) -> Vec<String> {
        self.into_iter().map(Into::into).collect()
    }
}

impl<T: AsRef<str>> IntoColumns for &[T] {
    fn into_columns(self) -> Vec<String> {
        self.iter().map(|name| name.as_ref().to_owned()).collect()
    }
}

impl<T: AsRef<str>, const N: usize> IntoColumns for &[T; N] {
    fn into_columns(self) -> Vec<String> {
        self.as_slice().into_columns()
    }
}

impl<T: AsRef<str>> IntoColumns for &Vec<T> {
    fn into_columns(self) -> Vec<String> {
        self.as_slice().into_columns()
    }
}

/// An index to drop or find. A string is the index's name. An array or `Vec` lists the index's
/// columns, which give it the conventional name `{table}_{columns}_{kind}`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't name an index",
    label = "expected an index name or a list of its columns",
    note = "pass a name such as `\"users_email_unique\"`, or the columns such as `[\"email\"]`"
)]
pub trait IntoIndexName: private::IntoIndex {}

pub(super) use self::private::IndexRef;

mod private {
    use super::{IntoColumns, index_name};

    /// An index, named either directly or by its columns.
    #[derive(Debug)]
    pub enum IndexRef {
        Name(String),
        Columns(Vec<String>),
    }

    impl IndexRef {
        /// The index's name, by convention `{table}_{columns}_{suffix}` when it's named by its columns.
        pub(crate) fn name(self, table: &str, suffix: &str) -> String {
            match self {
                Self::Name(name) => name,
                Self::Columns(columns) => index_name(table, &columns, suffix),
            }
        }
    }

    pub trait IntoIndex {
        fn into_index(self) -> IndexRef;
    }

    impl IntoIndex for &str {
        fn into_index(self) -> IndexRef {
            IndexRef::Name(self.to_owned())
        }
    }

    impl IntoIndex for String {
        fn into_index(self) -> IndexRef {
            IndexRef::Name(self)
        }
    }

    impl<T: Into<String>, const N: usize> IntoIndex for [T; N] {
        fn into_index(self) -> IndexRef {
            IndexRef::Columns(self.into_columns())
        }
    }

    impl<T: Into<String>> IntoIndex for Vec<T> {
        fn into_index(self) -> IndexRef {
            IndexRef::Columns(self.into_columns())
        }
    }

    impl<T: AsRef<str>> IntoIndex for &[T] {
        fn into_index(self) -> IndexRef {
            IndexRef::Columns(self.into_columns())
        }
    }

    impl<T: AsRef<str>, const N: usize> IntoIndex for &[T; N] {
        fn into_index(self) -> IndexRef {
            IndexRef::Columns(self.into_columns())
        }
    }

    impl<T: AsRef<str>> IntoIndex for &Vec<T> {
        fn into_index(self) -> IndexRef {
            IndexRef::Columns(self.into_columns())
        }
    }
}

impl IntoIndexName for &str {}
impl IntoIndexName for String {}
impl<T: Into<String>, const N: usize> IntoIndexName for [T; N] {}
impl<T: Into<String>> IntoIndexName for Vec<T> {}
impl<T: AsRef<str>> IntoIndexName for &[T] {}
impl<T: AsRef<str>, const N: usize> IntoIndexName for &[T; N] {}
impl<T: AsRef<str>> IntoIndexName for &Vec<T> {}
