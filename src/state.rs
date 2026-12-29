//! `state.json`: what the service has to remember across restarts (D9).

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::files;
use crate::images::ImageId;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// By pool name. A pool stays in here after it's taken out of the config.
    pub pools: BTreeMap<String, PoolState>,
    /// When the last finished check for upstream releases started.
    pub last_check: Option<DateTime<Utc>>,
    /// Releases that couldn't be built, or whose image didn't pass its test.
    pub failures: Vec<Failure>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub image: ImageId,
    /// Counted at the start of each try, so one that takes the host down counts
    /// too.
    pub tries: u32,
    pub last_try: DateTime<Utc>,
    /// The scheduler doesn't try it again.
    pub given_up: bool,
}

impl State {
    pub fn failure(&self, image: &ImageId) -> Option<&Failure> {
        self.failures.iter().find(|f| f.image == *image)
    }

    fn failure_mut(&mut self, image: &ImageId, now: DateTime<Utc>) -> &mut Failure {
        let found = self.failures.iter().position(|f| f.image == *image);
        let at = found.unwrap_or_else(|| {
            self.failures.push(Failure {
                image: *image,
                tries: 0,
                last_try: now,
                given_up: false,
            });
            self.failures.len() - 1
        });
        &mut self.failures[at]
    }

    /// Returns which try it is.
    pub fn begin_try(&mut self, image: &ImageId, now: DateTime<Utc>) -> u32 {
        let failure = self.failure_mut(image, now);
        failure.tries += 1;
        failure.last_try = now;
        failure.tries
    }

    /// The try was interrupted, so it says nothing about the image.
    pub fn undo_try(&mut self, image: &ImageId) {
        for failure in &mut self.failures {
            if failure.image == *image {
                failure.tries = failure.tries.saturating_sub(1);
            }
        }
        self.failures.retain(|f| f.tries > 0 || f.given_up);
    }

    pub fn give_up(&mut self, image: &ImageId, now: DateTime<Utc>) {
        self.failure_mut(image, now).given_up = true;
    }

    pub fn forget_failure(&mut self, image: &ImageId) {
        self.failures.retain(|f| f.image != *image);
    }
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

    /// Changes the state. If `change` fails or the state can't be saved, nothing
    /// changes. Nobody else reads or changes the state in the meantime.
    pub fn update<T>(&self, change: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        let mut state = self.lock();
        let mut new = state.clone();
        let result = change(&mut new)?;
        if new != *state {
            files::write_atomic(&self.path, &serde_json::to_vec_pretty(&new)?)?;
            *state = new;
        }
        Ok(result)
    }

    pub fn update_pool(&self, name: &str, change: impl FnOnce(&mut PoolState)) -> Result<()> {
        self.update(|state| {
            change(state.pools.entry(name.to_owned()).or_default());
            Ok(())
        })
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
    fn tries_are_counted_until_the_image_works() {
        let (a, b) = (image("ubuntu24/20261129.29"), image("ubuntu24/20261206.31"));
        let now: DateTime<Utc> = "2026-12-29T12:00:00Z".parse().unwrap();
        let later = now + chrono::Duration::days(1);
        let mut state = State::default();
        assert_eq!(state.begin_try(&a, now), 1);
        assert_eq!(state.begin_try(&a, later), 2);
        assert_eq!(state.failure(&a).unwrap().last_try, later);
        state.undo_try(&a);
        assert_eq!(state.failure(&a).unwrap().tries, 1);
        state.undo_try(&a);
        assert_eq!(state.failure(&a), None);

        state.begin_try(&a, now);
        state.give_up(&b, now);
        state.undo_try(&b);
        assert!(state.failure(&b).unwrap().given_up);
        state.forget_failure(&a);
        assert_eq!(state.failures.len(), 1);
    }

    #[test]
    fn a_state_file_of_an_older_version_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let old = r#"{ "pools": { "a": { "active": null, "previous": null, "paused": true } } }"#;
        std::fs::write(dir.path().join("state.json"), old).unwrap();
        let state = StateStore::load(dir.path()).unwrap().get();
        assert!(state.pools["a"].paused);
        assert_eq!((state.last_check, state.failures.len()), (None, 0));
    }

    #[test]
    fn a_broken_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("state.json"), "{").unwrap();
        assert!(StateStore::load(dir.path()).is_err());
    }
}
