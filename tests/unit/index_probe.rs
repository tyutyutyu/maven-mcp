//! Observes what index builds do with the archives below a registered directory, on whatever
//! thread they run.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Event {
    /// A class archive was opened.
    Opened,
    /// These bytes of an archive came from its file rather than from memory.
    FileRead { start: u64, end: u64 },
    /// The facts of one class file are about to be read.
    ClassFile,
}

type Observer = Arc<dyn Fn(&Path, Event) + Send + Sync>;

static OBSERVERS: Mutex<Vec<(PathBuf, Observer)>> = Mutex::new(Vec::new());

/// Removes the observer of its directory when dropped.
pub(super) struct Registration(PathBuf);

impl Drop for Registration {
    fn drop(&mut self) {
        OBSERVERS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(root, _)| *root != self.0);
    }
}

pub(super) fn observe(
    root: &Path,
    observer: impl Fn(&Path, Event) + Send + Sync + 'static,
) -> Registration {
    OBSERVERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((root.to_owned(), Arc::new(observer)));
    Registration(root.to_owned())
}

pub(super) fn emit(path: &Path, event: Event) {
    // The observer runs without the lock, so it may block.
    let observer = OBSERVERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|(root, _)| path.starts_with(root))
        .map(|(_, observer)| Arc::clone(observer));
    if let Some(observer) = observer {
        observer(path, event);
    }
}
