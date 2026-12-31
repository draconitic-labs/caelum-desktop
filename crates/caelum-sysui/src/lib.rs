//! Shared pieces of Caelum's system dialogs: the polkit agent and the portal
//! backend. Both are wisp apps that run no window until a request arrives,
//! serve D-Bus from wisp's own event loop, and draw their dialogs in the
//! colours of `caelum.toml`.

pub mod bus;
pub mod memory;
pub mod pump;
#[cfg(feature = "testbus")]
pub mod testbus;
pub mod theme;
