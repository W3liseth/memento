//! macOS et Linux : aucun décodeur pour l'instant.

use std::path::Path;

use anyhow::Result;

use super::Picture;
use crate::media::mp4::Movie;
use crate::system::unavailable;

/// N'existe jamais : `open` échoue toujours.
pub(crate) enum Film {}

impl Film {
    pub fn open(_path: &Path, _movie: &Movie) -> Result<Self> {
        Err(unavailable("Lecteur de clips"))
    }

    pub fn seek(&mut self, _ticks: i64) -> Result<Option<i64>> {
        match *self {}
    }

    pub fn seek_key(&mut self, _ticks: i64) -> Result<Option<i64>> {
        match *self {}
    }

    pub fn advance(&mut self) -> Result<bool> {
        match *self {}
    }

    pub fn time(&self) -> Option<i64> {
        match *self {}
    }

    pub fn size(&self) -> (u32, u32) {
        match *self {}
    }

    pub fn picture(&mut self, _bounds: (u32, u32)) -> Result<Picture> {
        match *self {}
    }
}
