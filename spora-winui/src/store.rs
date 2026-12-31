//! Saved connections, persisted as JSON under the user's config directory.
//!
//! A share is the core's: an opaque blob (share id, secret, its relays) made
//! by the service under the device's identity, its URL a pure function of
//! it. The file keeps it base64.

use crate::i18n::trf;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedConnection {
    pub id: String,
    pub label: String,
    /// The share blob (spora-core's `Share::to_blob`).
    #[serde(with = "base64_bytes")]
    pub share: Vec<u8>,
    /// The share link, a pure function of the blob, kept so the detail pane
    /// can show and copy it while the share is off.
    pub url: String,
    /// Unix seconds.
    pub created_at: i64,
    /// Unix seconds of the last session start/stop or peer event; 0 = never.
    pub last_activity: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UseConnection {
    pub id: String,
    pub label: String,
    pub url: String,
    pub created_at: i64,
    pub last_activity: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Store {
    pub shared: Vec<SharedConnection>,
    pub uses: Vec<UseConnection>,
    /// False for the in-memory demo store (SPORA_UI_DEMO): never written.
    #[serde(skip)]
    persist: bool,
}

pub fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

impl Store {
    fn path() -> PathBuf {
        let dir = directories::ProjectDirs::from("", "", "spora")
            .map(|d| d.config_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        dir.join("connections.json")
    }

    pub fn load() -> Self {
        let path = Self::path();
        let mut store = match fs::read_to_string(&path) {
            Ok(data) => match serde_json::from_str::<Store>(&data) {
                Ok(store) => store,
                Err(e) => {
                    // Never let a corrupt file be silently replaced by an
                    // empty one: the shares in it cannot be made again (a new
                    // share is a new link).
                    let bak = path.with_extension("json.bak");
                    log::error!(
                        "connections file unreadable ({e}); keeping it as {}",
                        bak.display()
                    );
                    let _ = fs::rename(&path, &bak);
                    Store::default()
                }
            },
            Err(_) => Self::default(),
        };
        store.persist = true;
        store
    }

    /// An in-memory store that is never written to disk.
    pub fn ephemeral() -> Self {
        Self::default()
    }

    /// Atomic: written to a sibling temp file and renamed over the target,
    /// so an interrupted write never leaves a truncated file behind.
    pub fn save(&self) {
        if !self.persist {
            return;
        }
        let path = Self::path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let data = match serde_json::to_string_pretty(self) {
            Ok(d) => d,
            Err(e) => {
                log::error!("could not serialise connections: {e}");
                return;
            }
        };
        let tmp = path.with_extension("json.tmp");
        if let Err(e) = fs::write(&tmp, data).and_then(|_| fs::rename(&tmp, &path)) {
            log::error!("could not save connections to {}: {e}", path.display());
            let _ = fs::remove_file(&tmp);
        }
    }

    pub fn add_shared(&mut self, label: String, share: Vec<u8>, url: String) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        self.shared.push(SharedConnection {
            id: id.clone(),
            label,
            share,
            url,
            created_at: now(),
            last_activity: 0,
        });
        self.save();
        id
    }

    /// Give a share a new link (a new share blob), keeping its id and name.
    pub fn replace_share(&mut self, id: &str, share: Vec<u8>, url: String) {
        if let Some(c) = self.shared.iter_mut().find(|c| c.id == id) {
            c.share = share;
            c.url = url;
            c.created_at = now();
            self.save();
        }
    }

    pub fn add_use(&mut self, label: String, url: String) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        self.uses.push(UseConnection {
            id: id.clone(),
            label,
            url,
            created_at: now(),
            last_activity: 0,
        });
        self.save();
        id
    }

    pub fn remove_shared(&mut self, id: &str) {
        self.shared.retain(|c| c.id != id);
        self.save();
    }

    pub fn remove_use(&mut self, id: &str) {
        self.uses.retain(|c| c.id != id);
        self.save();
    }

    pub fn rename_shared(&mut self, id: &str, label: String) {
        if let Some(c) = self.shared.iter_mut().find(|c| c.id == id) {
            c.label = label;
        }
        self.save();
    }

    pub fn rename_use(&mut self, id: &str, label: String) {
        if let Some(c) = self.uses.iter_mut().find(|c| c.id == id) {
            c.label = label;
        }
        self.save();
    }

    pub fn set_share_url(&mut self, id: &str, url: &str) {
        if let Some(c) = self.shared.iter_mut().find(|c| c.id == id)
            && c.url != url
        {
            c.url = url.to_string();
            self.save();
        }
    }

    pub fn touch_shared(&mut self, id: &str) {
        if let Some(c) = self.shared.iter_mut().find(|c| c.id == id) {
            c.last_activity = now();
            self.save();
        }
    }

    pub fn touch_use(&mut self, id: &str) {
        if let Some(c) = self.uses.iter_mut().find(|c| c.id == id) {
            c.last_activity = now();
            self.save();
        }
    }

    /// "Connection N" — the default name for a new share or link, N being
    /// the first number not already used by an entry of that role.
    pub fn next_label(&self, share: bool) -> String {
        let taken: Vec<&str> = if share {
            self.shared.iter().map(|c| c.label.as_str()).collect()
        } else {
            self.uses.iter().map(|c| c.label.as_str()).collect()
        };
        let mut n = 1;
        loop {
            let candidate = trf("Connection {}", &[&n]);
            if !taken.contains(&candidate.as_str()) {
                return candidate;
            }
            n += 1;
        }
    }
}

mod base64_bytes {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer, de::Error as _};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(d)?;
        STANDARD.decode(text).map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_share_blob_round_trips_as_base64() {
        let mut store = Store::default();
        store.shared.push(SharedConnection {
            id: "a".into(),
            label: "Mom".into(),
            share: b"sSHR\x01\xffabc".to_vec(),
            url: "https://spora.to/s/x".into(),
            created_at: 1,
            last_activity: 0,
        });
        let written = serde_json::to_string(&store).unwrap();
        assert!(written.contains(r#""share":"c1NIUgH/YWJj""#), "{written}");
        let read: Store = serde_json::from_str(&written).unwrap();
        assert_eq!(read.shared[0].share, b"sSHR\x01\xffabc");
    }
}
