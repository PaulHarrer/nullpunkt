//! `russh`-based SSH tunnel using password or private-key authentication.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use russh::Disconnect;
use russh::client::{self, Config as ClientConfig, Handle};
use russh::keys::{Algorithm, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use secrecy::{ExposeSecret, SecretString};
use tokio::io::{AsyncRead, AsyncWrite};

use super::known_hosts::KnownHostsStore;
use crate::config::{SshAuthMethod, SshTunnelConfig};
use crate::error::DbError;

/// Client handler error: either a russh protocol error or a [`DbError`]
/// produced by host-key verification (for example a TOFU mismatch).
#[derive(Debug)]
enum HandlerError {
    Russh(russh::Error),
    Db(DbError),
}

impl fmt::Display for HandlerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HandlerError::Russh(err) => write!(f, "{err}"),
            HandlerError::Db(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for HandlerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            HandlerError::Russh(err) => Some(err),
            HandlerError::Db(err) => Some(err),
        }
    }
}

impl From<russh::Error> for HandlerError {
    fn from(err: russh::Error) -> Self {
        Self::Russh(err)
    }
}

impl From<DbError> for HandlerError {
    fn from(err: DbError) -> Self {
        Self::Db(err)
    }
}

/// Verifies the server's host key via [`KnownHostsStore`] during the SSH
/// handshake.
struct ClientHandler {
    known_hosts: KnownHostsStore,
    host: String,
    port: u16,
}

impl client::Handler for ClientHandler {
    type Error = HandlerError;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = server_public_key.public_key();
        match self
            .known_hosts
            .check_and_record(&self.host, self.port, &key)
        {
            Ok(_) => Ok(true),
            Err(err) => Err(HandlerError::Db(err)),
        }
    }
}

/// An authenticated SSH connection usable as a jump host.
///
/// Cloning is not provided; wrap in an `Arc` to share. Dropping the value
/// triggers an asynchronous disconnect when a Tokio runtime is available;
/// call [`SshTunnel::close`] to await the disconnect explicitly.
pub struct SshTunnel {
    handle: Arc<Handle<ClientHandler>>,
    host: String,
    port: u16,
    closed: AtomicBool,
}

impl fmt::Debug for SshTunnel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SshTunnel")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("closed", &self.closed.load(Ordering::Relaxed))
            .finish()
    }
}

impl SshTunnel {
    /// Connect to the SSH server in `cfg`, verify its host key against
    /// `known_hosts` (Trust-On-First-Use), and authenticate as `cfg.username`.
    ///
    /// `secret` is the SSH password for [`SshAuthMethod::Password`], or the
    /// optional private-key passphrase for [`SshAuthMethod::PrivateKey`].
    /// `timeout` bounds the TCP connect, handshake and authentication as a
    /// whole; `None` means no explicit timeout.
    ///
    /// Errors never contain secrets. Host key mismatches return
    /// [`DbError::SshHostKeyMismatch`]; transport/handshake failures return
    /// [`DbError::SshConnect`]; missing/wrong credentials or unreadable key
    /// files return [`DbError::SshAuth`].
    pub async fn connect(
        cfg: &SshTunnelConfig,
        secret: Option<&SecretString>,
        known_hosts: &KnownHostsStore,
        timeout: Option<Duration>,
    ) -> Result<Self, DbError> {
        cfg.validate()?;
        let connect_future = connect_inner(cfg, secret, known_hosts);
        match timeout {
            Some(limit) => match tokio::time::timeout(limit, connect_future).await {
                Ok(result) => result,
                Err(_) => Err(DbError::SshConnect(format!(
                    "SSH connection to {}:{} timed out after {} ms",
                    cfg.host,
                    cfg.port,
                    limit.as_millis()
                ))),
            },
            None => connect_future.await,
        }
    }

    /// Open a `direct-tcpip` channel through the tunnel to
    /// `target_host:target_port` (resolved from the SSH server's side).
    pub async fn open_stream(
        &self,
        target_host: &str,
        target_port: u16,
    ) -> Result<impl AsyncRead + AsyncWrite + Unpin + Send + 'static, DbError> {
        let channel = self
            .handle
            .channel_open_direct_tcpip(
                target_host.to_owned(),
                u32::from(target_port),
                "127.0.0.1",
                0,
            )
            .await
            .map_err(|err| {
                // The SSH session itself works here; only the target is unreachable.
                let hint = if matches!(
                    err,
                    russh::Error::ChannelOpenFailure(russh::ChannelOpenFailure::ConnectFailed)
                ) {
                    ". SSH login succeeded, but the SSH server could not reach the database. \
                     Check the database host and port as seen from the SSH server"
                } else {
                    ""
                };
                DbError::SshConnect(format!(
                    "cannot open SSH channel to {target_host}:{target_port} via {}:{}: {err}{hint}",
                    self.host, self.port
                ))
            })?;
        Ok(channel.into_stream())
    }

    /// Disconnect the SSH session. Idempotent.
    pub async fn close(&self) -> Result<(), DbError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        if self.handle.is_closed() {
            return Ok(());
        }
        match self
            .handle
            .disconnect(Disconnect::ByApplication, "", "en")
            .await
        {
            Ok(()) | Err(russh::Error::SendError) => Ok(()),
            Err(err) => Err(DbError::SshConnect(format!(
                "failed to close SSH tunnel to {}:{}: {err}",
                self.host, self.port
            ))),
        }
    }
}

impl Drop for SshTunnel {
    fn drop(&mut self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let handle = Arc::clone(&self.handle);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
            });
        }
    }
}

async fn connect_inner(
    cfg: &SshTunnelConfig,
    secret: Option<&SecretString>,
    known_hosts: &KnownHostsStore,
) -> Result<SshTunnel, DbError> {
    let handler = ClientHandler {
        known_hosts: known_hosts.clone(),
        host: cfg.host.clone(),
        port: cfg.port,
    };
    let ssh_config = ClientConfig {
        nodelay: true,
        ..ClientConfig::default()
    };
    let mut handle = client::connect(Arc::new(ssh_config), (cfg.host.as_str(), cfg.port), handler)
        .await
        .map_err(|err| map_connect_error(err, cfg))?;

    let auth_result = match &cfg.auth {
        SshAuthMethod::Password => {
            let Some(secret) = secret else {
                let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
                return Err(DbError::SshAuth(format!(
                    "SSH password is required for user `{}` at {}:{}",
                    cfg.username, cfg.host, cfg.port
                )));
            };
            handle
                .authenticate_password(cfg.username.clone(), secret.expose_secret().to_owned())
                .await
                .map_err(|err| {
                    DbError::SshAuth(format!(
                        "SSH password authentication with {}:{} failed: {err}",
                        cfg.host, cfg.port
                    ))
                })
        }
        SshAuthMethod::PrivateKey { key_path } => {
            authenticate_with_key(&mut handle, cfg, key_path, secret).await
        }
    };

    let authenticated = match auth_result {
        Ok(result) => result.success(),
        Err(err) => {
            let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
            return Err(err);
        }
    };
    if !authenticated {
        let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
        return Err(DbError::SshAuth(format!(
            "SSH authentication failed for user `{}` at {}:{}",
            cfg.username, cfg.host, cfg.port
        )));
    }

    Ok(SshTunnel {
        handle: Arc::new(handle),
        host: cfg.host.clone(),
        port: cfg.port,
        closed: AtomicBool::new(false),
    })
}

async fn authenticate_with_key(
    handle: &mut Handle<ClientHandler>,
    cfg: &SshTunnelConfig,
    key_path: &str,
    secret: Option<&SecretString>,
) -> Result<russh::client::AuthResult, DbError> {
    let passphrase = secret
        .map(|secret| secret.expose_secret())
        .filter(|passphrase| !passphrase.is_empty());
    let key = russh::keys::load_secret_key(key_path, passphrase)
        .map_err(|err| map_key_error(key_path, passphrase.is_some(), err))?;

    let hash_alg = if matches!(key.algorithm(), Algorithm::Rsa { .. }) {
        handle
            .best_supported_rsa_hash()
            .await
            .ok()
            .flatten()
            .flatten()
    } else {
        None
    };

    handle
        .authenticate_publickey(
            cfg.username.clone(),
            PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg),
        )
        .await
        .map_err(|err| {
            DbError::SshAuth(format!(
                "SSH public-key authentication with {}:{} failed: {err}",
                cfg.host, cfg.port
            ))
        })
}

fn map_connect_error(err: HandlerError, cfg: &SshTunnelConfig) -> DbError {
    match err {
        HandlerError::Db(db_err) => db_err,
        HandlerError::Russh(russh::Error::IO(io_err)) => DbError::SshConnect(format!(
            "cannot connect to SSH server {}:{}: {io_err}",
            cfg.host, cfg.port
        )),
        HandlerError::Russh(other) => DbError::SshConnect(format!(
            "SSH handshake with {}:{} failed: {other}",
            cfg.host, cfg.port
        )),
    }
}

/// Whether `err` means the key is encrypted and no passphrase was given.
fn is_missing_passphrase_error(err: &russh::keys::Error) -> bool {
    match err {
        russh::keys::Error::KeyIsEncrypted => true,
        // PuTTY `.ppk` keys report this through `PpkParseError`, which
        // `ssh-key` does not export, so only its message can be compared.
        russh::keys::Error::SshKey(russh::keys::ssh_key::Error::Ppk(inner)) => {
            inner.to_string() == "private key is encrypted"
        }
        _ => false,
    }
}

fn map_key_error(key_path: &str, has_passphrase: bool, err: russh::keys::Error) -> DbError {
    match err {
        err if is_missing_passphrase_error(&err) => DbError::SshAuth(format!(
            "SSH private key `{key_path}` is encrypted; a passphrase is required"
        )),
        russh::keys::Error::IO(io_err) => DbError::SshAuth(format!(
            "cannot read SSH private key `{key_path}`: {io_err}"
        )),
        other if has_passphrase => DbError::SshAuth(format!(
            "failed to decrypt SSH private key `{key_path}` with the provided passphrase \
             (wrong passphrase or unsupported/corrupt key): {other}"
        )),
        other => DbError::SshAuth(format!(
            "failed to load SSH private key `{key_path}`: {other}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use argon2::{Algorithm as Argon2Algorithm, Argon2, Params, Version};
    use hmac::{Hmac, KeyInit, Mac};
    use russh::keys::key::safe_rng;
    use russh::keys::ssh_encoding::base64::{Base64, Encoding};
    use russh::keys::ssh_key::rand_core::Rng;
    use russh::keys::ssh_key::sha2::Sha256;
    use russh::keys::ssh_key::{Cipher, LineEnding};
    use russh::keys::{HashAlg, PrivateKey};
    use russh::server::{Auth, Msg as ServerMsg, Session, VerifiedPublicKey};
    use sha1::{Digest, Sha1};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::ssh::KnownHostStatus;

    // Every key is generated at runtime, so none is stored in the repository.
    fn random_key() -> PrivateKey {
        PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).expect("generate key")
    }

    fn pkcs8_pem(key: &PrivateKey) -> String {
        let mut pem = Vec::new();
        russh::keys::encode_pkcs8_pem(key, &mut pem).expect("encode PKCS#8");
        String::from_utf8(pem).expect("PEM is ASCII")
    }

    fn encrypted_openssh(key: &PrivateKey, passphrase: &str) -> String {
        key.encrypt_with_cipher(&mut safe_rng(), Cipher::Aes256Cbc, passphrase)
            .expect("encrypt key")
            .to_openssh(LineEnding::LF)
            .expect("encode OpenSSH")
            .to_string()
    }

    #[derive(Clone, Copy)]
    enum PpkVersion {
        V2,
        V3,
    }

    /// Append `bytes` as an SSH string: big-endian `u32` length, then the bytes.
    fn put_string(buf: &mut Vec<u8>, bytes: &[u8]) {
        let len = u32::try_from(bytes.len()).expect("string length");
        buf.extend_from_slice(&len.to_be_bytes());
        buf.extend_from_slice(bytes);
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// A `{name}-Lines` section: base64 wrapped at 64 characters.
    fn ppk_lines(name: &str, blob: &[u8]) -> String {
        let encoded = Base64::encode_string(blob);
        let mut section = format!("{name}-Lines: {}\n", encoded.len().div_ceil(64));
        for (index, ch) in encoded.chars().enumerate() {
            if index > 0 && index % 64 == 0 {
                section.push('\n');
            }
            section.push(ch);
        }
        section.push('\n');
        section
    }

    fn hmac_hex<M: Mac + KeyInit>(key: &[u8], input: &[u8]) -> String {
        let mut mac = <M as KeyInit>::new_from_slice(key).expect("HMAC key");
        mac.update(input);
        hex(&mac.finalize().into_bytes())
    }

    /// Encode `key` as a PuTTY `.ppk` file, encrypted if `passphrase` is given.
    fn ppk(key: &PrivateKey, version: PpkVersion, passphrase: Option<&str>) -> String {
        const ALGORITHM: &str = "ssh-ed25519";
        const COMMENT: &str = "nullpunkt-test";

        let encryption = if passphrase.is_some() {
            "aes256-cbc"
        } else {
            "none"
        };
        let number = match version {
            PpkVersion::V2 => 2,
            PpkVersion::V3 => 3,
        };
        let public_blob = key.public_key().to_bytes().expect("public blob");
        let keypair = key.key_data().ed25519().expect("Ed25519 key");
        let mut private_blob = Vec::new();
        put_string(&mut private_blob, keypair.private.as_ref());

        let mut file = format!(
            "PuTTY-User-Key-File-{number}: {ALGORITHM}\n\
             Encryption: {encryption}\n\
             Comment: {COMMENT}\n"
        );
        file.push_str(&ppk_lines("Public", &public_blob));

        let mut aes_key = [0u8; 32];
        let mut iv = [0u8; 16];
        let mac_key = match version {
            PpkVersion::V2 => {
                if let Some(passphrase) = passphrase {
                    let mut hashes = Vec::new();
                    for counter in 0u32..2 {
                        let input = [&counter.to_be_bytes()[..], passphrase.as_bytes()].concat();
                        hashes.extend_from_slice(&Sha1::digest(input));
                    }
                    aes_key.copy_from_slice(&hashes[..32]);
                }
                let input = format!(
                    "putty-private-key-file-mac-key{}",
                    passphrase.unwrap_or_default()
                );
                Sha1::digest(input).to_vec()
            }
            PpkVersion::V3 => match passphrase {
                None => Vec::new(),
                Some(passphrase) => {
                    let mut salt = [0u8; 16];
                    safe_rng().fill_bytes(&mut salt);
                    let params = Params::new(8192, 1, 1, None).expect("Argon2 parameters");
                    let mut derived = [0u8; 80];
                    Argon2::new(Argon2Algorithm::Argon2id, Version::V0x13, params)
                        .hash_password_into(passphrase.as_bytes(), &salt, &mut derived)
                        .expect("Argon2");
                    aes_key.copy_from_slice(&derived[..32]);
                    iv.copy_from_slice(&derived[32..48]);
                    file.push_str(&format!(
                        "Key-Derivation: Argon2id\n\
                         Argon2-Memory: 8192\n\
                         Argon2-Passes: 1\n\
                         Argon2-Parallelism: 1\n\
                         Argon2-Salt: {}\n",
                        hex(&salt)
                    ));
                    derived[48..].to_vec()
                }
            },
        };

        if passphrase.is_some() {
            let padding = private_blob.len().next_multiple_of(16) - private_blob.len();
            let digest = Sha1::digest(&private_blob);
            private_blob.extend_from_slice(&digest[..padding]);
        }

        // The MAC covers the padded plaintext, so compute it before encrypting.
        let mut mac_input = Vec::new();
        for part in [
            ALGORITHM.as_bytes(),
            encryption.as_bytes(),
            COMMENT.as_bytes(),
            public_blob.as_slice(),
            private_blob.as_slice(),
        ] {
            put_string(&mut mac_input, part);
        }
        let mac = match version {
            PpkVersion::V2 => hmac_hex::<Hmac<Sha1>>(&mac_key, &mac_input),
            PpkVersion::V3 => hmac_hex::<Hmac<Sha256>>(&mac_key, &mac_input),
        };

        if passphrase.is_some() {
            Cipher::Aes256Cbc
                .encrypt(&aes_key, &iv, &mut private_blob)
                .expect("AES-256-CBC");
        }
        file.push_str(&ppk_lines("Private", &private_blob));
        file.push_str(&format!("Private-MAC: {mac}\n"));
        file
    }

    #[derive(Clone)]
    struct TestSshServer;

    impl russh::server::Handler for TestSshServer {
        type Error = russh::Error;

        async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
            if user == "tunnel" && password == "secret" {
                Ok(Auth::Accept)
            } else {
                Ok(Auth::reject())
            }
        }

        async fn auth_publickey(
            &mut self,
            user: &str,
            _key: VerifiedPublicKey<'_>,
        ) -> Result<Auth, Self::Error> {
            if user == "tunnel" {
                Ok(Auth::Accept)
            } else {
                Ok(Auth::reject())
            }
        }

        async fn channel_open_direct_tcpip(
            &mut self,
            channel: russh::Channel<ServerMsg>,
            host_to_connect: &str,
            port_to_connect: u32,
            _originator_address: &str,
            _originator_port: u32,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            // Port 0 stands for a target forbidden by the server's policy.
            if port_to_connect == 0 {
                reply
                    .reject(russh::ChannelOpenFailure::AdministrativelyProhibited)
                    .await;
                return Ok(());
            }
            let target = format!("{host_to_connect}:{port_to_connect}");
            let Ok(mut tcp) = tokio::net::TcpStream::connect(&target).await else {
                reply.reject(russh::ChannelOpenFailure::ConnectFailed).await;
                return Ok(());
            };
            reply.accept().await;
            tokio::spawn(async move {
                let mut stream = channel.into_stream();
                let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
            });
            Ok(())
        }
    }

    async fn start_ssh_server(host_key: &PrivateKey) -> u16 {
        let config = Arc::new(russh::server::Config {
            keys: vec![host_key.clone()],
            auth_rejection_time: Duration::from_millis(0),
            auth_rejection_time_initial: Some(Duration::from_millis(0)),
            inactivity_timeout: Some(Duration::from_secs(10)),
            ..Default::default()
        });
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind ssh listener");
        let port = listener.local_addr().expect("local addr").port();
        tokio::spawn(async move {
            loop {
                let Ok((socket, _peer)) = listener.accept().await else {
                    break;
                };
                let config = Arc::clone(&config);
                tokio::spawn(async move {
                    if let Ok(session) =
                        russh::server::run_stream(config, socket, TestSshServer).await
                    {
                        let _ = session.await;
                    }
                });
            }
        });
        port
    }

    async fn start_echo_server() -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind echo listener");
        let port = listener.local_addr().expect("local addr").port();
        tokio::spawn(async move {
            loop {
                let Ok((socket, _peer)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (mut reader, mut writer) = socket.into_split();
                    let _ = tokio::io::copy(&mut reader, &mut writer).await;
                });
            }
        });
        port
    }

    fn password_config(port: u16) -> SshTunnelConfig {
        SshTunnelConfig {
            enabled: true,
            host: "127.0.0.1".into(),
            port,
            username: "tunnel".into(),
            auth: SshAuthMethod::Password,
        }
    }

    #[tokio::test]
    async fn password_auth_tofu_and_direct_tcpip_forwarding() {
        let server_key = random_key();
        let ssh_port = start_ssh_server(&server_key).await;
        let echo_port = start_echo_server().await;
        let known_hosts = KnownHostsStore::in_memory();
        let cfg = password_config(ssh_port);
        let secret = SecretString::from("secret".to_string());

        let tunnel = SshTunnel::connect(
            &cfg,
            Some(&secret),
            &known_hosts,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("tunnel connect");

        // First connection recorded the server host key (TOFU).
        assert_eq!(
            known_hosts
                .check_and_record("127.0.0.1", ssh_port, server_key.public_key())
                .unwrap(),
            KnownHostStatus::Known
        );

        let mut stream = tunnel
            .open_stream("127.0.0.1", echo_port)
            .await
            .expect("open direct-tcpip channel");
        stream.write_all(b"hello through ssh").await.unwrap();
        let mut buf = vec![0u8; b"hello through ssh".len()];
        stream.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello through ssh");
        tunnel.close().await.expect("close tunnel");

        // A second connection still matches the stored key and succeeds.
        let tunnel2 = SshTunnel::connect(
            &cfg,
            Some(&secret),
            &known_hosts,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("second tunnel connect");
        tunnel2.close().await.unwrap();
    }

    #[tokio::test]
    async fn unreachable_target_error_hints_at_database_host_and_port() {
        let ssh_port = start_ssh_server(&random_key()).await;
        let secret = SecretString::from("secret".to_string());
        let tunnel = SshTunnel::connect(
            &password_config(ssh_port),
            Some(&secret),
            &KnownHostsStore::in_memory(),
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("tunnel connect");

        // Bind and drop a listener to get a port nothing listens on.
        let closed_port = TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let hint = "Check the database host and port as seen from the SSH server";

        let err = tunnel
            .open_stream("127.0.0.1", closed_port)
            .await
            .err()
            .expect("closed target port must fail");
        assert!(
            matches!(&err, DbError::SshConnect(msg)
                if msg.contains(&format!("127.0.0.1:{closed_port}")) && msg.contains(hint)),
            "got {err:?}"
        );

        // A policy rejection is not a wrong host or port, so it gets no hint.
        let err = tunnel
            .open_stream("127.0.0.1", 0)
            .await
            .err()
            .expect("prohibited target must fail");
        assert!(
            matches!(&err, DbError::SshConnect(msg) if !msg.contains(hint)),
            "got {err:?}"
        );
        tunnel.close().await.unwrap();
    }

    #[tokio::test]
    async fn host_key_mismatch_is_rejected_with_fingerprints() {
        let server_key = random_key();
        let ssh_port = start_ssh_server(&server_key).await;
        let known_hosts = KnownHostsStore::in_memory();
        let other = random_key().public_key().clone();
        known_hosts
            .check_and_record("127.0.0.1", ssh_port, &other)
            .unwrap();

        let expected = other.fingerprint(HashAlg::Sha256).to_string();
        let actual = server_key
            .public_key()
            .fingerprint(HashAlg::Sha256)
            .to_string();

        let secret = SecretString::from("secret".to_string());
        let err = SshTunnel::connect(
            &password_config(ssh_port),
            Some(&secret),
            &known_hosts,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect_err("host key mismatch must fail");
        match err {
            DbError::SshHostKeyMismatch {
                host,
                port,
                expected: got_expected,
                actual: got_actual,
            } => {
                assert_eq!(host, "127.0.0.1");
                assert_eq!(port, ssh_port);
                assert_eq!(got_expected, expected);
                assert_eq!(got_actual, actual);
            }
            other => panic!("expected SshHostKeyMismatch, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn password_errors_are_mapped_without_secrets() {
        let ssh_port = start_ssh_server(&random_key()).await;
        let known_hosts = KnownHostsStore::in_memory();
        let cfg = password_config(ssh_port);

        let err = SshTunnel::connect(&cfg, None, &known_hosts, Some(Duration::from_secs(5)))
            .await
            .expect_err("missing password must fail");
        assert!(
            matches!(&err, DbError::SshAuth(msg) if msg.contains("password is required")),
            "got {err:?}"
        );
        assert!(!err.to_string().contains("secret"));

        let wrong = SecretString::from("top-secret-wrong".to_string());
        let err = SshTunnel::connect(
            &cfg,
            Some(&wrong),
            &known_hosts,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect_err("wrong password must fail");
        assert!(
            matches!(&err, DbError::SshAuth(msg) if msg.contains("authentication failed")),
            "got {err:?}"
        );
        assert!(!err.to_string().contains("top-secret-wrong"));
        assert!(!format!("{err:?}").contains("top-secret-wrong"));
    }

    #[tokio::test]
    async fn private_key_auth_and_passphrase_errors() {
        let ssh_port = start_ssh_server(&random_key()).await;
        let known_hosts = KnownHostsStore::in_memory();
        let dir = tempfile::tempdir().unwrap();

        let plain_path = dir.path().join("id_ed25519");
        std::fs::write(&plain_path, pkcs8_pem(&random_key())).unwrap();
        let cfg = SshTunnelConfig {
            enabled: true,
            host: "127.0.0.1".into(),
            port: ssh_port,
            username: "tunnel".into(),
            auth: SshAuthMethod::PrivateKey {
                key_path: plain_path.to_string_lossy().into_owned(),
            },
        };
        let tunnel = SshTunnel::connect(&cfg, None, &known_hosts, Some(Duration::from_secs(5)))
            .await
            .expect("private key auth");
        tunnel.close().await.unwrap();

        let encrypted_path = dir.path().join("id_encrypted");
        std::fs::write(&encrypted_path, encrypted_openssh(&random_key(), "blabla")).unwrap();
        let encrypted_cfg = SshTunnelConfig {
            auth: SshAuthMethod::PrivateKey {
                key_path: encrypted_path.to_string_lossy().into_owned(),
            },
            ..cfg.clone()
        };

        // Encrypted key without passphrase → clear "passphrase is required".
        let err = SshTunnel::connect(
            &encrypted_cfg,
            None,
            &KnownHostsStore::in_memory(),
            Some(Duration::from_secs(5)),
        )
        .await
        .expect_err("no passphrase");
        assert!(
            matches!(&err, DbError::SshAuth(msg) if msg.contains("passphrase is required")),
            "got {err:?}"
        );

        // Wrong passphrase → clear decrypt error that never echoes the secret.
        let wrong = SecretString::from("wrong-passphrase".to_string());
        let err = SshTunnel::connect(
            &encrypted_cfg,
            Some(&wrong),
            &KnownHostsStore::in_memory(),
            Some(Duration::from_secs(5)),
        )
        .await
        .expect_err("wrong passphrase");
        assert!(
            matches!(&err, DbError::SshAuth(msg) if msg.contains("wrong passphrase")),
            "got {err:?}"
        );
        assert!(!err.to_string().contains("wrong-passphrase"));

        // Correct passphrase decrypts the key and authenticates.
        let correct = SecretString::from("blabla".to_string());
        let tunnel = SshTunnel::connect(
            &encrypted_cfg,
            Some(&correct),
            &known_hosts,
            Some(Duration::from_secs(5)),
        )
        .await
        .expect("encrypted key with correct passphrase");
        tunnel.close().await.unwrap();

        // Missing key file is an auth error naming the path only.
        let missing_cfg = SshTunnelConfig {
            auth: SshAuthMethod::PrivateKey {
                key_path: dir
                    .path()
                    .join("does-not-exist")
                    .to_string_lossy()
                    .into_owned(),
            },
            ..cfg
        };
        let err = SshTunnel::connect(
            &missing_cfg,
            None,
            &KnownHostsStore::in_memory(),
            Some(Duration::from_secs(5)),
        )
        .await
        .expect_err("missing key");
        assert!(
            matches!(&err, DbError::SshAuth(msg) if msg.contains("cannot read SSH private key")),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn handshake_timeout_is_respected() {
        // Accept the TCP connection but never send an SSH identification.
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_task = tokio::spawn(async move {
            let (_socket, _peer) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let cfg = password_config(port);
        let secret = SecretString::from("secret".to_string());
        let err = SshTunnel::connect(
            &cfg,
            Some(&secret),
            &KnownHostsStore::in_memory(),
            Some(Duration::from_millis(100)),
        )
        .await
        .expect_err("handshake should time out");
        assert!(
            matches!(&err, DbError::SshConnect(msg) if msg.contains("timed out")),
            "got {err:?}"
        );
        accept_task.abort();
    }

    /// Write `key` to a file in `dir` and return a config authenticating with it.
    fn key_file_config(
        dir: &tempfile::TempDir,
        name: &str,
        key: &str,
        port: u16,
    ) -> SshTunnelConfig {
        let path = dir.path().join(name);
        std::fs::write(&path, key).unwrap();
        SshTunnelConfig {
            auth: SshAuthMethod::PrivateKey {
                key_path: path.to_string_lossy().into_owned(),
            },
            ..password_config(port)
        }
    }

    // The test server accepts any public key, so the decoded key is checked here.
    #[test]
    fn ppk_files_decode_to_generated_public_key() {
        let client_key = random_key();
        for (name, version, passphrase) in [
            ("v2 plain", PpkVersion::V2, None),
            ("v2 encrypted", PpkVersion::V2, Some("blabla")),
            ("v3 plain", PpkVersion::V3, None),
            ("v3 encrypted", PpkVersion::V3, Some("blabla")),
        ] {
            let file = ppk(&client_key, version, passphrase);
            let key = russh::keys::decode_secret_key(&file, passphrase)
                .unwrap_or_else(|err| panic!("{name}: {err}"));
            assert_eq!(
                key.public_key().key_data(),
                client_key.public_key().key_data(),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn ppk_private_key_auth_v2_and_v3() {
        let ssh_port = start_ssh_server(&random_key()).await;
        let known_hosts = KnownHostsStore::in_memory();
        let dir = tempfile::tempdir().unwrap();
        let client_key = random_key();
        let passphrase = SecretString::from("blabla".to_string());

        for (name, version, secret) in [
            ("v2_plain.ppk", PpkVersion::V2, None),
            ("v2_enc.ppk", PpkVersion::V2, Some(&passphrase)),
            ("v3_plain.ppk", PpkVersion::V3, None),
            ("v3_enc.ppk", PpkVersion::V3, Some(&passphrase)),
        ] {
            let file = ppk(&client_key, version, secret.map(|s| s.expose_secret()));
            let cfg = key_file_config(&dir, name, &file, ssh_port);
            let tunnel =
                SshTunnel::connect(&cfg, secret, &known_hosts, Some(Duration::from_secs(5)))
                    .await
                    .unwrap_or_else(|err| panic!("{name}: {err}"));
            tunnel.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn encrypted_ppk_passphrase_errors() {
        let ssh_port = start_ssh_server(&random_key()).await;
        let client_key = random_key();
        let dir = tempfile::tempdir().unwrap();
        let empty = SecretString::from(String::new());
        let wrong = SecretString::from("wrong-passphrase".to_string());

        for (name, version) in [
            ("v2_enc.ppk", PpkVersion::V2),
            ("v3_enc.ppk", PpkVersion::V3),
        ] {
            let file = ppk(&client_key, version, Some("blabla"));
            let cfg = key_file_config(&dir, name, &file, ssh_port);
            let key_path = dir.path().join(name).to_string_lossy().into_owned();
            let required =
                format!("SSH private key `{key_path}` is encrypted; a passphrase is required");

            for secret in [None, Some(&empty)] {
                let err = SshTunnel::connect(
                    &cfg,
                    secret,
                    &KnownHostsStore::in_memory(),
                    Some(Duration::from_secs(5)),
                )
                .await
                .expect_err("no passphrase");
                assert!(
                    matches!(&err, DbError::SshAuth(msg) if msg.contains(&required)),
                    "{name}: got {err:?}"
                );
            }

            let err = SshTunnel::connect(
                &cfg,
                Some(&wrong),
                &KnownHostsStore::in_memory(),
                Some(Duration::from_secs(5)),
            )
            .await
            .expect_err("wrong passphrase");
            assert!(
                matches!(&err, DbError::SshAuth(msg) if msg.contains("wrong passphrase")),
                "{name}: got {err:?}"
            );
            assert!(!err.to_string().contains("wrong-passphrase"));
            assert!(!format!("{err:?}").contains("wrong-passphrase"));
        }
    }
}
