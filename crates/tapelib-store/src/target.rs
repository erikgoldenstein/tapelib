//! The archive as an ingest [`Target`] (travel stores, the CLI, tests).

use std::io::Read;

use tapelib_core::event::AgentClock;
use tapelib_core::id::{ContentId, IngestId};
use tapelib_core::ingest::{CarrierFacts, WalkAccounting};
use tapelib_core::wire::{Offered, Sealed, SourceEvidence};
use tapelib_ingest::{Error as IErr, Result as IResult, Target};

use crate::{Archive, Error};

impl From<Error> for IErr {
    fn from(e: Error) -> Self {
        match e {
            Error::Failed(f) => Self::Failed(f),
            Error::Offset { have, .. } => Self::Offset(have),
            other => Self::Target(other.to_string()),
        }
    }
}

impl Target for Archive {
    fn name(&self) -> String {
        self.config().location.id.clone()
    }
    fn begin(
        &mut self,
        source_kind: &str,
        carrier: CarrierFacts,
        agent: AgentClock,
        read_only: bool,
    ) -> IResult<IngestId> {
        Ok(Archive::begin(
            self,
            source_kind,
            carrier,
            agent,
            read_only,
        )?)
    }
    fn scanned(
        &mut self,
        id: IngestId,
        walk: WalkAccounting,
        collisions: Vec<Vec<Vec<u8>>>,
    ) -> IResult<()> {
        Ok(Archive::scanned(self, id, walk, collisions)?)
    }
    fn offer(&mut self, id: IngestId, files: Vec<Offered>) -> IResult<Vec<ContentId>> {
        Ok(Archive::offer(self, id, files)?)
    }
    fn staged_len(&mut self, c: ContentId) -> IResult<u64> {
        Ok(Archive::staged_len(self, c))
    }
    fn receive(&mut self, c: ContentId, offset: u64, body: &mut dyn Read) -> IResult<u64> {
        Ok(Archive::receive(self, c, offset, body)?)
    }
    fn staged(&mut self, id: IngestId) -> IResult<()> {
        Archive::staged(self, id)?;
        Ok(())
    }
    fn verify(&mut self, id: IngestId, ev: &SourceEvidence) -> IResult<Option<String>> {
        Ok(Archive::verify(self, id, ev)?)
    }
    fn seal(&mut self, id: IngestId) -> IResult<Sealed> {
        Ok(Archive::seal(self, id)?)
    }
    fn state(&mut self, id: IngestId) -> IResult<Option<String>> {
        if let Some((_, s)) = self.open_ingests().into_iter().find(|(i, _)| *i == id) {
            return Ok(Some(s.to_owned()));
        }
        Ok(self
            .catalog()
            .ingest(id)
            .map_err(Error::from)?
            .map(|r| r.state))
    }
}
