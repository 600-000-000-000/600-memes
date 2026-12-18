use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::Value;

const AVATAR_BASE: &str = "https://600.wtf/";

#[derive(Default)]
pub struct Members {
    pub pubkeys: HashSet<String>,
    pub names: HashMap<String, String>,
    pub avatars: HashMap<String, String>,
}

impl Members {
    /// Loads `nostr.json` (name -> hex pubkey) and `members.json` (NIP-05 id + img).
    /// On any error, logs it and returns an empty member set.
    pub fn load(nostr_json: &Path, members_json: &Path) -> Self {
        match Self::try_load(nostr_json, members_json) {
            Ok(m) => {
                tracing::info!(
                    "Loaded {} members ({} with avatars)",
                    m.pubkeys.len(),
                    m.avatars.len()
                );
                m
            }
            Err(e) => {
                tracing::error!("Failed to load member data: {e}");
                Self::default()
            }
        }
    }

    fn try_load(
        nostr_json: &Path,
        members_json: &Path,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let nostr: Value = serde_json::from_str(&std::fs::read_to_string(nostr_json)?)?;
        let names_to_pk: HashMap<String, String> = nostr
            .get("names")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .map(|(name, pk)| {
                pk.as_str()
                    .map(|pk| (name.clone(), pk.to_lowercase()))
                    .ok_or("non-string pubkey")
            })
            .collect::<Result<_, _>>()?;

        let names = names_to_pk
            .iter()
            .map(|(n, pk)| (pk.clone(), n.clone()))
            .collect();

        let members: Value = serde_json::from_str(&std::fs::read_to_string(members_json)?)?;
        let mut avatars = HashMap::new();
        for member in members
            .get("members")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let nostr_id = member.get("nostr").and_then(Value::as_str).unwrap_or("");
            let img = member.get("img").and_then(Value::as_str).unwrap_or("");
            let Some((nip05_name, _)) = nostr_id.split_once('@') else {
                continue;
            };
            if img.is_empty() {
                continue;
            }
            if let Some(pk) = names_to_pk.get(nip05_name) {
                avatars.insert(pk.clone(), format!("{AVATAR_BASE}{img}"));
            }
        }

        Ok(Self {
            pubkeys: names_to_pk.into_values().collect(),
            names,
            avatars,
        })
    }
}
