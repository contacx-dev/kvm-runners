//! `state.json`: what the service has to remember across restarts (D9).

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::files;
use crate::images::ImageId;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// By pool name. A pool stays in here after it's taken out of the config.
    pub pools: BTreeMap<String, PoolState>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PoolState {
    /// The image that new VMs start from.
    pub active: Option<ImageId>,
    /// The one before it, to go back to.
    pub previous: Option<ImageId>,
    /// Set by `kvm-runners pool drain`.
    pub paused: bool,
}

impl PoolState {
    pub fn activate(&mut self, image: ImageId) {
        if self.active != Some(image) {
            self.previous = self.active.replace(image);
        }
    }
}

/// The state in memory and on disk. Shared by the tasks of the service.
pub struct StateStore {
    path: PathBuf,
    state: Mutex<State>,
}

impl StateStore {
    pub fn load(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join("state.json");
        let state = match std::fs::read(&path) {
            Ok(text) => serde_json::from_slice(&text)
                .with_context(|| format!("can't parse {}", path.display()))?,
            Err(e) if e.kind() == ErrorKind::NotFound => State::default(),
            Err(e) => return Err(e).with_context(|| format!("can't read {}", path.display())),
        };
        Ok(Self {
            path,
            state: Mutex::new(state),
        })
    }

    pub fn get(&self) -> State {
        self.lock().clone()
    }

    pub fn pool(&self, name: &str) -> PoolState {
        self.lock().pools.get(name).cloned().unwrap_or_default()
    }

    /// Changes the state of a pool. If it can't be saved, nothing changes.
    pub fn update_pool(&self, name: &str, change: impl FnOnce(&mut PoolState)) -> Result<()> {
        let mut state = self.lock();
        let mut new = state.clone();
        change(new.pools.entry(name.to_owned()).or_default());
        if new != *state {
            files::write_atomic(&self.path, &serde_json::to_vec_pretty(&new)?)?;
            *state = new;
        }
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(s: &str) -> ImageId {
        s.parse().unwrap()
    }

    #[test]
    fn activating_keeps_the_previous_image() {
        let (old, new) = (image("ubuntu24/20261129.29"), image("ubuntu24/20261206.31"));
        let mut pool = PoolState::default();
        pool.activate(old);
        assert_eq!((pool.active, pool.previous), (Some(old), None));
        pool.activate(new);
        pool.activate(new);
        assert_eq!((pool.active, pool.previous), (Some(new), Some(old)));
        // A rollback, after which the other one is the one to go back to.
        pool.activate(old);
        assert_eq!((pool.active, pool.previous), (Some(old), Some(new)));
    }

    #[test]
    fn the_state_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::load(dir.path()).unwrap();
        assert_eq!(store.get(), State::default());
        store
            .update_pool("a", |pool| {
                pool.activate(image("ubuntu24/20261129.29-minimal"));
                pool.paused = true;
            })
            .unwrap();
        let again = StateStore::load(dir.path()).unwrap();
        assert_eq!(again.get(), store.get());
        assert!(again.pool("a").paused && !again.pool("b").paused);
        let text = std::fs::read_to_string(dir.path().join("state.json")).unwrap();
        assert!(
            text.contains(r#""active": "ubuntu24/20261129.29-minimal""#),
            "{text}"
        );
    }

    #[test]
    fn a_change_that_cannot_be_saved_is_not_made() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::load(&dir.path().join("missing")).unwrap();
        assert!(store.update_pool("a", |pool| pool.paused = true).is_err());
        assert!(!store.pool("a").paused);
    }

    #[test]
    fn a_broken_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("state.json"), "{").unwrap();
        assert!(StateStore::load(dir.path()).is_err());
    }
}
