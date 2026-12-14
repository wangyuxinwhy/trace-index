//! Concrete Runtime trace adapters.

pub(crate) mod antigravity;
pub(crate) mod canonical;
pub(crate) mod claude;
pub(crate) mod codex;
pub(crate) mod dsh;
pub(crate) mod kimi;
pub(crate) mod pi;
pub(crate) mod traex;
pub(crate) mod workbuddy;

fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}
