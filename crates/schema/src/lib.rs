//! Catalog objects and their validation.
//!
//! A [`Catalog`] describes a cluster's table groups and tables (document 03
//! section 1). [`Catalog::validate`] applies the rules of document 03
//! section 1.1, each with its own [`Error`] code, and [`Catalog::check`]
//! also says where the broken rule is. [`Catalog::encode`] and
//! [`Catalog::decode`] are the versioned binary form of section 1.2, and
//! [`Table::row_size_max`] is the static row bound of section 2.4.

use granite_base::constants::{FORMAT, FormatConstants};
use granite_types::key::Order;
use granite_types::storage::encode_fixed;
use granite_types::{TimePrecision, Type, Value};
use std::collections::BTreeSet;

mod encoding;

pub use encoding::{ENCODING_VERSION, decode_type, encode_type};

/// The tables of a cluster, with the schema version they belong to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Catalog {
    /// Schema version; every schema change gives a new one (document 03 section 1).
    pub version: u64,
    pub groups: Vec<TableGroup>,
}

/// Tables that share a partition key, so rows with the same partition key
/// value live in the same tablet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableGroup {
    pub name: String,
    pub partitioning: Partitioning,
    /// The columns, by name and type, every primary key in the group starts with.
    pub partition_key: Vec<Column>,
    pub tables: Vec<Table>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Partitioning {
    Hash,
    Range,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Table {
    pub name: String,
    pub kind: Kind,
    pub columns: Vec<Column>,
    /// Indexes into `columns`, in key order.
    pub primary_key: Vec<(u16, Order)>,
    /// `None` is a table that declared no layout, which is rejected: there is no default.
    pub layout: Option<Layout>,
    pub retention: Retention,
    /// The time segments of the table, if it declares them (document 01
    /// section 5): one tree per time bucket.
    pub time_bucket: Option<TimeBucket>,
}

/// A time bucket on a `Timestamp` column of the primary key: a row whose
/// column holds `t`, in units of 10^-p seconds, belongs to bucket
/// `floor(t / w)`, `w` being the width in those units. The bucket depends on
/// the value and the schema alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeBucket {
    /// Index into the table's columns.
    pub column: u16,
    /// The width of a bucket, in milliseconds.
    pub width_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub ty: Type,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Immutable,
    Versioned,
}

/// How a table's columns are grouped in parts (document 01 section 4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Layout {
    /// One group holding every column.
    Row,
    /// One group per column.
    Columnar,
    /// Explicit groups of column indexes; each column in exactly one.
    Groups(Vec<Vec<u16>>),
}

/// How long rows (immutable tables) or old versions (versioned tables) are kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retention {
    Forever,
    ArchiveAfterMs(u64),
    DropAfterMs(u64),
}

/// Why a catalog was rejected: one code per rule of document 03 section
/// 1.1, plus the two decoding failures. The numbers are part of the protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Error {
    /// The bytes are not a catalog encoding.
    Malformed = 1,
    /// The encoding version is not one this binary reads.
    UnknownVersion = 2,
    TooManyGroups = 3,
    TooManyTables = 4,
    TooManyColumns = 5,
    InvalidName = 6,
    DuplicateName = 7,
    InvalidType = 8,
    EmptyKey = 9,
    UnknownColumn = 10,
    RepeatedKeyColumn = 11,
    KeyColumnNotAllowed = 12,
    PartitionKeyNotPrefix = 13,
    KeyTooLarge = 14,
    RowTooLarge = 15,
    NoLayout = 16,
    LayoutGroups = 17,
    RetentionUnsupported = 18,
    /// The time bucket's column is not a `Timestamp` column of the table.
    TimeBucketColumn = 19,
    /// The time bucket's column is not an ascending primary key column in
    /// the partition key or right after it.
    TimeBucketKey = 20,
    /// The time bucket's width is not a whole number, at least 1, of the
    /// column's units, or does not fit an `i64` of them.
    TimeBucketWidth = 21,
}

/// Where in a catalog [`Catalog::check`] found a broken rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Invalid {
    pub error: Error,
    /// Index into [`Catalog::groups`].
    pub group: usize,
    /// Index into the group's tables; `None` for the group itself and its partition key.
    pub table: Option<usize>,
    pub at: At,
}

/// The part of a group or table that breaks a rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum At {
    Name,
    /// A column of the table, or of the group's partition key.
    Column(usize),
    /// The primary key, or the group's partition key, as a whole.
    Key,
    /// A primary key entry, by its position in the key.
    KeyColumn(usize),
    Layout,
    Retention,
    TimeBucket,
}

/// Bytes of a String or Bytes slot in a row: offset and length, both u32.
const SLOT: u64 = 8;

impl Catalog {
    /// Checks every rule of document 03 section 1.1; the first broken rule is returned.
    pub fn validate(&self) -> Result<(), Error> {
        self.check().map_err(|i| i.error)
    }

    /// [`Catalog::validate`], also saying where the broken rule is.
    pub fn check(&self) -> Result<(), Invalid> {
        let invalid = |error, group, table| Invalid {
            error,
            group,
            table,
            at: At::Name,
        };
        let max = FORMAT.tables_max as usize;
        if self.groups.len() > max {
            return Err(invalid(Error::TooManyGroups, max, None));
        }
        let tables: Vec<(usize, usize)> = (self.groups.iter().enumerate())
            .flat_map(|(g, group)| (0..group.tables.len()).map(move |t| (g, t)))
            .collect();
        if let Some(&(g, t)) = tables.get(max) {
            return Err(invalid(Error::TooManyTables, g, Some(t)));
        }
        unique(self.groups.iter().map(|g| &g.name)).map_err(|(e, g)| invalid(e, g, None))?;
        unique(tables.iter().map(|&(g, t)| &self.groups[g].tables[t].name)).map_err(|(e, i)| {
            let (g, t) = tables[i];
            invalid(e, g, Some(t))
        })?;
        for (g, group) in self.groups.iter().enumerate() {
            group.check().map_err(|(error, table, at)| Invalid {
                error,
                group: g,
                table,
                at,
            })?;
        }
        Ok(())
    }
}

impl TableGroup {
    fn check(&self) -> Result<(), (Error, Option<usize>, At)> {
        columns(&self.partition_key).map_err(|(e, i)| (e, None, At::Column(i)))?;
        if self.partition_key.is_empty() {
            return Err((Error::EmptyKey, None, At::Key));
        }
        // Checked here too, so that a group without tables is one a table can join.
        let mut key_size = 0;
        for (i, c) in self.partition_key.iter().enumerate() {
            key_size +=
                c.ty.key_size_max()
                    .map_err(|_| (Error::KeyColumnNotAllowed, None, At::Column(i)))?;
        }
        if key_size > FORMAT.primary_key_size_max {
            return Err((Error::KeyTooLarge, None, At::Key));
        }
        for (i, t) in self.tables.iter().enumerate() {
            t.check().map_err(|(e, at)| (e, Some(i), at))?;
            let key = t
                .primary_key
                .iter()
                .map(|(i, _)| &t.columns[usize::from(*i)]);
            if t.primary_key.len() < self.partition_key.len()
                || !self.partition_key.iter().zip(key).all(|(p, c)| p == c)
            {
                return Err((Error::PartitionKeyNotPrefix, Some(i), At::Key));
            }
            // The time column decides the bucket, so a key lives in one
            // bucket only and a uniqueness check reads that bucket alone;
            // and a scan within a partition, in key order, meets the
            // buckets in ascending order (document 01 section 5).
            if let Some(bucket) = t.time_bucket {
                let place = t
                    .primary_key
                    .iter()
                    .position(|&k| k == (bucket.column, Order::Asc));
                if place.is_none_or(|p| p > self.partition_key.len()) {
                    return Err((Error::TimeBucketKey, Some(i), At::TimeBucket));
                }
            }
        }
        Ok(())
    }
}

impl Table {
    fn check(&self) -> Result<(), (Error, At)> {
        columns(&self.columns).map_err(|(e, i)| (e, At::Column(i)))?;
        let column = |i: u16| self.columns.get(usize::from(i));
        match &self.layout {
            None => return Err((Error::NoLayout, At::Layout)),
            Some(Layout::Groups(groups)) => {
                let mut seen = BTreeSet::new();
                for &i in groups.iter().flatten() {
                    column(i).ok_or((Error::UnknownColumn, At::Layout))?;
                    if !seen.insert(i) {
                        return Err((Error::LayoutGroups, At::Layout));
                    }
                }
                if seen.len() != self.columns.len() || groups.iter().any(Vec::is_empty) {
                    return Err((Error::LayoutGroups, At::Layout));
                }
            }
            Some(Layout::Row | Layout::Columnar) => {}
        }
        if self.primary_key.is_empty() {
            return Err((Error::EmptyKey, At::Key));
        }
        let mut seen = BTreeSet::new();
        let mut key_size = 0;
        for (k, &(i, _)) in self.primary_key.iter().enumerate() {
            let at = At::KeyColumn(k);
            let c = column(i).ok_or((Error::UnknownColumn, at))?;
            if !seen.insert(i) {
                return Err((Error::RepeatedKeyColumn, at));
            }
            key_size +=
                c.ty.key_size_max()
                    .map_err(|_| (Error::KeyColumnNotAllowed, at))?;
        }
        if key_size > FORMAT.primary_key_size_max {
            return Err((Error::KeyTooLarge, At::Key));
        }
        let size = self.row_size_max();
        if !row_fits(size, &FORMAT) || size + self.part_overhead() > FORMAT.row_size_max {
            return Err((Error::RowTooLarge, At::Name));
        }
        match (self.kind, self.retention) {
            // Archiving and dropping rows need time segments (phase 7).
            (_, Retention::Forever) | (Kind::Versioned, Retention::DropAfterMs(_)) => {}
            _ => return Err((Error::RetentionUnsupported, At::Retention)),
        }
        if let Some(bucket) = self.time_bucket {
            let at = At::TimeBucket;
            let Some(Type::Timestamp(p)) = column(bucket.column).map(|c| &c.ty) else {
                return Err((Error::TimeBucketColumn, at));
            };
            bucket.width(*p).ok_or((Error::TimeBucketWidth, at))?;
        }
        Ok(())
    }

    /// The time bucket's column and its width in the column's units, if the
    /// table, which must be valid, declares one.
    pub fn time_bucket_width(&self) -> Option<(u16, u64)> {
        let bucket = self.time_bucket?;
        let Type::Timestamp(p) = self.columns[usize::from(bucket.column)].ty else {
            panic!("a valid table's time bucket is on a Timestamp column");
        };
        Some((bucket.column, bucket.width(p).expect("a valid width")))
    }

    /// The static upper bound of [`Table::encode_row`]'s output, from the
    /// column types alone (document 03 section 2.4).
    pub fn row_size_max(&self) -> u64 {
        self.columns.iter().map(|c| column_size_max(&c.ty)).sum()
    }

    /// Bytes a part adds to the table's largest row (document 01 section 4,
    /// Format): the hidden `_ts`, a `u64`; a group chunk's version byte; and
    /// a codec id per column, `_ts` included, two for a Nullable one. The
    /// row limit counts them, so that a chunk of one row fits a part.
    // shortcut: no `_tombstone` (document 01 section 4) is counted, as no part
    // carries one yet; the card that writes it into versioned tables' parts
    // adds its byte and codec id here.
    fn part_overhead(&self) -> u64 {
        let nullable = |ty: &Type| match ty {
            Type::LowCardinality(inner) => matches!(**inner, Type::Nullable(_)),
            ty => matches!(ty, Type::Nullable(_)),
        };
        let ids: u64 = self
            .columns
            .iter()
            .map(|c| 1 + u64::from(nullable(&c.ty)))
            .sum();
        8 + 1 + 1 + ids
    }

    /// Encodes one row (document 03 section 2.4): each column in declaration
    /// order, then the heap of String and Bytes contents. The table must be
    /// part of a valid catalog.
    pub fn encode_row(&self, values: &[Value]) -> Result<Vec<u8>, granite_types::Error> {
        if values.len() != self.columns.len() {
            return Err(granite_types::Error::ColumnCount);
        }
        let (mut row, mut heap) = (Vec::new(), Vec::new());
        for (c, v) in self.columns.iter().zip(values) {
            c.ty.check(v)?;
            encode_column(&c.ty, v, &mut row, &mut heap)?;
        }
        row.extend(heap);
        assert!(row.len() as u64 <= self.row_size_max());
        Ok(row)
    }
}

impl TimeBucket {
    /// The width in units of 10^-`p` seconds: a whole number from 1 to
    /// `i64::MAX`, or `None`.
    fn width(&self, p: TimePrecision) -> Option<u64> {
        let digits = match p {
            TimePrecision::Seconds => 0,
            TimePrecision::Millis => 3,
            TimePrecision::Micros => 6,
            TimePrecision::Nanos => 9,
        };
        let scaled = u128::from(self.width_ms) * 10u128.pow(digits);
        let units = u64::try_from(scaled / 1_000).ok()?;
        (scaled % 1_000 == 0 && (1..=i64::MAX as u64).contains(&units)).then_some(units)
    }
}

/// A row fits when it is within the row limit and, with a message header,
/// within one message.
fn row_fits(size: u64, f: &FormatConstants) -> bool {
    size <= f.row_size_max && size + f.header_size <= f.message_size_max
}

/// Checks a column list: count, names, types. The error comes with the
/// index of the column that breaks the rule.
fn columns(columns: &[Column]) -> Result<(), (Error, usize)> {
    let max = FORMAT.columns_per_table_max as usize;
    if columns.len() > max {
        return Err((Error::TooManyColumns, max));
    }
    unique(columns.iter().map(|c| &c.name))?;
    for (i, c) in columns.iter().enumerate() {
        c.ty.validate().map_err(|_| (Error::InvalidType, i))?;
    }
    Ok(())
}

/// Names are 1 to 255 bytes and unique in their scope. The error comes with
/// the index of the offending name.
fn unique<'a>(names: impl Iterator<Item = &'a String>) -> Result<(), (Error, usize)> {
    let mut seen = BTreeSet::new();
    for (i, name) in names.enumerate() {
        if name.is_empty() || name.len() > usize::from(u8::MAX) {
            return Err((Error::InvalidName, i));
        }
        if !seen.insert(name) {
            return Err((Error::DuplicateName, i));
        }
    }
    Ok(())
}

/// The most bytes a value of `ty` takes in a row: its storage width, or a
/// slot plus `max` heap bytes for String and Bytes.
pub fn column_size_max(ty: &Type) -> u64 {
    match ty {
        Type::Nullable(inner) => 1 + column_size_max(inner),
        Type::LowCardinality(inner) => column_size_max(inner),
        Type::String { max } | Type::Bytes { max } => SLOT + u64::from(*max),
        ty => u64::from(ty.fixed_width().expect("every other type is fixed-width")),
    }
}

fn encode_column(
    ty: &Type,
    value: &Value,
    row: &mut Vec<u8>,
    heap: &mut Vec<u8>,
) -> Result<(), granite_types::Error> {
    if ty.fixed_width().is_some() {
        return encode_fixed(ty, value, row);
    }
    let bytes = match (ty, value) {
        // A valid type has no Nullable under a Nullable, so the slot follows the flag.
        (Type::Nullable(_), Value::Null) => {
            row.extend([0; 1 + SLOT as usize]);
            return Ok(());
        }
        (Type::Nullable(inner), v) => {
            row.push(1);
            return encode_column(inner, v, row, heap);
        }
        (Type::LowCardinality(inner), v) => return encode_column(inner, v, row, heap),
        (_, Value::String(s)) => s.as_bytes(),
        (_, Value::Bytes(b)) => b,
        _ => return Err(granite_types::Error::Mismatch),
    };
    for n in [heap.len(), bytes.len()] {
        let n = u32::try_from(n).expect("a valid table's row is within the row limit");
        row.extend(n.to_le_bytes());
    }
    heap.extend(bytes);
    Ok(())
}

#[cfg(test)]
mod tests;
