//! Test support: a loopback NNTP server, a loopback SOCKS5 proxy, a loopback PostgreSQL
//! login, a deterministic yEnc corpus and generated Matroska files.
//!
//! Dev-dependency only. Never link this into the product binary.

mod corpus;
pub mod mkv;
mod postgres;
mod server;
mod socks;

pub use corpus::{Article, Corpus, placed, post};
pub use mkv::{BlockRecord, GeneratedMkv, MkvSpec, SubtitleSpec, TrackRecord};
pub use postgres::{FakePostgres, Login};
pub use server::{Impairment, LoopbackServer};
pub use socks::{SocksConfig, SocksProxy};
