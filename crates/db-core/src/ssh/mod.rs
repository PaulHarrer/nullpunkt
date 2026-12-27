//! Driver-agnostic SSH tunnel support for Nullpunkt.
//!
//! * [`KnownHostsStore`] implements Trust-On-First-Use host key verification
//!   using an app-owned `known_hosts` file.
//! * [`SshTunnel`] owns an authenticated `russh` client session and opens
//!   `direct-tcpip` channels as async streams.
//!
//! The code is built on `russh` with its `ring` crypto backend only; there is
//! no OpenSSL and no aws-lc-rs dependency anywhere in the tree. Secrets are
//! passed as [`secrecy::SecretString`] and are never included in errors or
//! `Debug` output.

mod known_hosts;
mod tunnel;

pub use known_hosts::{KnownHostStatus, KnownHostsStore};
pub use russh::keys::PublicKey as SshPublicKey;
pub use tunnel::SshTunnel;
