//! Active on-disk schema.

pub(crate) use super::schema_v5::{
    CREATE_SCHEMA, CREATE_SECONDARY_INDEXES, DROP_SECONDARY_INDEXES, SECONDARY_INDEX_NAMES,
    STORAGE_FORMAT, secondary_index_needs_upgrade,
};
