//! Base (OP Stack) worker.
//!
//! - [`discovery`]: connect (WebSocket or IPC), token checks, pool discovery, snapshots
//! - [`drift`]: compares the bot's pool copy with the chain after a model mismatch
//! - [`pins`]: Base validity-transaction state pins (shadow: measured only)
//! - [`integrity`]: block linkage, received events, and the halt/resume gate
//! - [`verify`]: chain identity, missed-block repair, the second provider
//! - [`quoter`]: our quotes against the exchanges' own on-chain quoters
//! - [`mirror`]: in-memory pool state updated from `Sync` / `Swap` / `Mint` / `Burn` logs
//! - [`sim`]: eth_call simulation of the executor (state override in shadow mode)
//! - [`local_sim`]: the same executor run locally in revm (`SIM_BACKEND=revm|hybrid`)
//! - [`state_cache`]: contract code and storage revm reads, with the mirror written on top
//! - [`submit`]: live sending behind the circuit breakers
//! - [`worker`]: the event loop tying it together

pub mod bindings;
pub mod config;
pub mod discovery;
pub mod drift;
pub mod integrity;
pub mod local_sim;
pub mod mirror;
pub mod pins;
pub mod quoter;
pub mod select;
pub mod sim;
pub mod state_cache;
pub mod submit;
pub mod verify;
pub mod worker;

pub use config::{BaseConfig, IntegritySettings, LiveSafety, Settings, SimBackend, Transport};
pub use verify::IdentityError;
pub use worker::BaseWorker;
