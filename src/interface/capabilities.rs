//! An offline catalogue of capabilities that are present in the running binary.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::adapters::adapter::AdapterKind;
use crate::interface::{template, update};

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Capabilities {
    templates: Vec<String>,
    runtimes: Vec<String>,
    features: Vec<String>,
}

impl Capabilities {
    pub(crate) fn installed() -> Self {
        Self {
            templates: sorted_names(template::builtin_names()),
            runtimes: sorted_names(AdapterKind::ALL_NAMES.iter().copied()),
            features: sorted_names([
                crate::adapters::runtime::canonical::CAPABILITY_ID,
                crate::indexing::converter::CAPABILITY_ID,
                crate::storage::regex::CAPABILITY_ID,
                update::agent::CAPABILITY_ID,
            ]),
        }
    }

    pub(crate) fn has_capability(&self, id: &str) -> bool {
        self.ids().any(|name| name == id)
    }

    pub(crate) fn has_runtime(&self, id: &str) -> bool {
        self.runtimes.iter().any(|name| name == id)
    }

    pub(crate) fn valid(&self) -> bool {
        let mut ids = HashSet::new();
        self.ids().all(|id| valid_id(id) && ids.insert(id))
    }

    fn ids(&self) -> impl Iterator<Item = &str> {
        self.templates
            .iter()
            .chain(&self.runtimes)
            .chain(&self.features)
            .map(String::as_str)
    }
}

fn sorted_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut names: Vec<_> = names.into_iter().map(str::to_owned).collect();
    names.sort_unstable();
    names
}

pub(crate) fn valid_id(id: &str) -> bool {
    id.len() <= 64
        && id.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

#[derive(Debug, Serialize)]
pub(crate) struct CapabilityReport {
    schema_version: u32,
    version: &'static str,
    capabilities: Capabilities,
}

impl CapabilityReport {
    pub(crate) fn installed() -> Self {
        Self {
            schema_version: 1,
            version: env!("CARGO_PKG_VERSION"),
            capabilities: Capabilities::installed(),
        }
    }
}
