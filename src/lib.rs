//! A sans-IO driver for the Ypsomed YpsoPump, implementing the `pump-shared`
//! contract.
//!
//! The pump has no command channel: every operation is a read or a write of
//! one numbered GATT characteristic. On firmware that carries the crypto
//! service each of those is an XChaCha20-Poly1305 message, split over 20-byte
//! frames and stamped with a write counter the pump refuses if it is not
//! ahead of the last one it saw. Most of this crate is that envelope; the
//! rest turns settings, system status and three history logs into the shared
//! model.
//!
//! No I/O happens here. [`DRIVER`] hands a host a `Box<dyn Engine>` that only
//! ever asks for BLE operations, storage, randomness and the use of a key the
//! host holds — including during pairing, where the server private key never
//! enters this crate.
//!
//! * [`protocol`] — the wire: framing, sealing, status codes, UUIDs, setting
//!   ids.
//! * [`counters`] — the write and read counters, across pump reboots.
//! * [`auth`] — the authorisation password derived from the serial.
//! * [`inspect_session`] — validating a session blob a host was handed,
//!   without exposing what is in it.
//! * `sim` — an in-process YpsoPump, behind the `sim` feature.

#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod auth;
pub mod counters;
mod driver;
mod engine;
pub mod protocol;
#[cfg(feature = "sim")]
pub mod sim;

pub use counters::{CounterError, CounterState, Counters, EpochChange};
pub use driver::{Ypso, DRIVER};
pub use engine::{inspect_session, SessionError, SessionSummary};
pub use protocol::{
    AttError, Characteristic, Crypto, Frames, Opened, ProtoError, PumpError, Reassembler, Service,
    Status,
};
