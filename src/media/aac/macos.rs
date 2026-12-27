//! macOS : aucun codec pour l'instant.

use std::convert::Infallible;

use anyhow::Result;

use crate::system::unavailable;

/// N'existe jamais : `new` échoue toujours.
pub(crate) struct Encoder {
    pub config: Vec<u8>,
    pub delay: i64,
    never: Infallible,
}

impl Encoder {
    pub fn new() -> Result<Self> {
        Err(unavailable("Encodage du son"))
    }

    pub fn push(&mut self, _pcm: &[i16], _sink: &mut dyn FnMut(&[u8])) -> Result<()> {
        match self.never {}
    }

    pub fn finish(&mut self, _sink: &mut dyn FnMut(&[u8])) -> Result<()> {
        match self.never {}
    }
}

/// N'existe jamais : `new` échoue toujours.
pub(crate) enum Decoder {}

impl Decoder {
    pub fn new(_config: &[u8]) -> Result<Self> {
        Err(unavailable("Décodage du son"))
    }

    pub fn decode(&mut self, _packet: &[u8], _out: &mut Vec<i16>) -> Result<()> {
        match *self {}
    }

    pub fn finish(&mut self, _out: &mut Vec<i16>) -> Result<()> {
        match *self {}
    }

    pub fn reset(&mut self) -> Result<()> {
        match *self {}
    }
}
