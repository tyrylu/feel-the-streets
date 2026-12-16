use rusqlite::types::{FromSql, FromSqlError, FromSqlResult};
use rusqlite::{types::{Assign, ValueRef}, ToSql};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntityRelationshipKind {
    OSMChild,
    Street,
    Address,
}

impl ToSql for EntityRelationshipKind {
    fn to_sql(&self, a: Assign) -> Result<(), rusqlite::Error> {
        use EntityRelationshipKind::*;
        let val = match self {
            OSMChild => 0,
            Street => 1,
            Address => 2,
        };
        a.assign_int(val)
    }
}

impl FromSql for EntityRelationshipKind {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        if let ValueRef::Integer(val) = value {
            match val {
                0 => Ok(EntityRelationshipKind::OSMChild),
                2 => Ok(EntityRelationshipKind::Address),
                1 => Ok(EntityRelationshipKind::Street),
                _ => Err(FromSqlError::OutOfRange(val)),
            }
        } else {
            Err(FromSqlError::InvalidType)
        }
    }
}
