//! No raw terminal backend: the editor always uses cooked line input.

use std::convert::Infallible;
use std::io;

use super::Event;

pub(crate) struct Term(Infallible);

impl Term {
    pub(crate) fn enter() -> io::Result<Option<Self>> {
        Ok(None)
    }

    pub(crate) fn read(&mut self) -> io::Result<Event> {
        match self.0 {}
    }

    pub(crate) fn size(&self) -> (usize, usize) {
        match self.0 {}
    }

    pub(crate) fn write(&mut self, _: &str) -> io::Result<()> {
        match self.0 {}
    }

    pub(crate) fn suspend(&mut self) -> io::Result<bool> {
        match self.0 {}
    }
}
