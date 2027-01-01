//! No watcher: results come back at the build's end.

use std::io;
use std::path::PathBuf;

use crate::stream::{Event, Watcher};

pub enum Inotify {}

impl Inotify {
    pub fn new(_: PathBuf) -> io::Result<Inotify> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn through(self, _: PathBuf) -> Inotify {
        match self {}
    }
}

impl Watcher for Inotify {
    fn watch(&mut self, _: &[u8]) -> io::Result<()> {
        match *self {}
    }
    fn list(&mut self, _: &[u8]) -> io::Result<Vec<(Vec<u8>, bool)>> {
        match *self {}
    }
    fn changed(&mut self, _: &[u8]) -> io::Result<i64> {
        match *self {}
    }
    fn events(&mut self) -> Vec<Event> {
        match *self {}
    }
}
