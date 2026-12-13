//! vork-classify: matches music albums in chosen libraries against
//! MusicBrainz and writes the result into each track's record, with how
//! sure the match is (ADR-0039). It reads records' attributes only, never
//! their content.

pub mod album;
pub mod conn;
pub mod score;
pub mod catalogue;
pub mod write;
pub mod serve;
pub mod settings;
pub mod libraries;
pub mod video;
pub mod tmdb;
pub mod vmatch;
pub mod review;
pub mod artist;
