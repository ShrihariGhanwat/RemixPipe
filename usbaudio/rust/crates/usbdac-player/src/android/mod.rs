//! Internal Android bridge; full resource retirement and standard distribution are pending.
mod cleanup;
mod commands;
mod configured_signal;
mod events;
mod jni;
mod lifetime;
mod typed_commands;
mod wire;
pub use jni::{AndroidRuntime, AttachTicket, NextSnapshot, Playback, Retirement, WhenBuilt};
