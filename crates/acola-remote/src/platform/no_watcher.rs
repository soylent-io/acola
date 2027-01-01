//! No watcher: results come back at the build's end.

use std::io;
use std::path::PathBuf;

use crate::stream::{Event, Watcher};

/// Never made. Not an empty enum: what follows a call with one counts as unreachable code.
pub struct Inotify(());

impl Inotify {
    pub fn new(_: PathBuf) -> io::Result<Inotify> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn through(self, _: PathBuf) -> Inotify {
        Inotify(())
    }
}

impl Watcher for Inotify {
    fn watch(&mut self, _: &[u8]) -> io::Result<()> {
        unreachable!()
    }
    fn list(&mut self, _: &[u8]) -> io::Result<Vec<(Vec<u8>, bool)>> {
        unreachable!()
    }
    fn changed(&mut self, _: &[u8]) -> io::Result<i64> {
        unreachable!()
    }
    fn at_rest(&mut self, _: &[u8]) -> bool {
        unreachable!()
    }
    fn events(&mut self) -> Vec<Event> {
        unreachable!()
    }
}
