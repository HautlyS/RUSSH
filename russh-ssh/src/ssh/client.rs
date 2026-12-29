//! SSH Client Implementation
//!
//! Handles the connection and authentication process for SSH sessions.
//!
//! # Requirements Coverage
//! - Requirement 1.2: Password and key-based authentication methods

use super::{AuthMethod, HostKeyCheck, SshConfig};
use crate::error::{ConnectionError, SshError};
use async_ssh2_tokio::client::{AuthMethod as SshAuthMethod, Client, ServerCheckMethod};
use std::net::ToSocketAddrs;
use std::path::Path;
use std::sync::Arc;

use super::forward::ForwardHandle;
use std::collections::HashMap;
use tokio::sync::RwLock;
use tokio::task::AbortHandle;
use uuid::Uuid;

type ForwardsMap = HashMap<Uuid, (Arc<ForwardHandle>, AbortHandle)>;

/// Async SSH Client wrapper
///
/// Provides SSH connection management with support for:
/// - Password authentication
/// - Public key authentication
/// - Command execution
/// - Port forwarding
pub struct SshClient {
    client: Option<Client>,
    config: Option<SshConfig>,
    pub(crate) forwards: Arc<RwLock<ForwardsMap>>,
}

impl Default for SshClient {
    fn default() -> Self {
        Self::new()
    }
}

impl SshClient {
    /// Create a new SSH client
    pub fn new() -> Self {
        Self {
            client: None,
            config: None,
            forwards: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Connect and authenticate to the remote host
    ///
    /// # Requirements Coverage
    /// - Requirement 1.2: Support password and key-based authentication methods
    pub async fn connect(&mut self, config: &SshConfig) -> Result<(), SshError> {
        let addr = format!("{}:{}", config.host, config.port);
        let socket_addr = addr
            .to_socket_addrs()
            .map_err(|e| ConnectionError::DnsResolution {
                host: config.host.clone(),
                reason: e.to_string(),
            })?
            .next()
            .ok_or_else(|| ConnectionError::DnsResolution {
                host: config.host.clone(),
                reason: "No address found".to_string(),
            })?;

        tracing::info!("Connecting to SSH server at {}", addr);

        // Convert our AuthMethod to async-ssh2-tokio's AuthMethod
        let auth_method = match &config.auth {
            AuthMethod::Password(password) => {
                tracing::debug!("Using password authentication");
                SshAuthMethod::with_password(password)
            }
            AuthMethod::PublicKey {
                key_path,
                passphrase,
            } => {
                tracing::debug!("Using public key authentication with key: {:?}", key_path);
                SshAuthMethod::with_key_file(key_path, passphrase.as_deref())
            }
            AuthMethod::Agent => {
                // Agent auth - not directly supported by async-ssh2-tokio
                tracing::warn!("SSH agent authentication not supported, falling back to error");
                return Err(SshError::AuthenticationFailed {
                    user: config.username.clone(),
                    reason: "SSH agent authentication not supported in this version".to_string(),
                });
            }
        };

        // Strict and AcceptNew must differ: async-ssh2-tokio's known-hosts
        // check records previously unseen keys, which is exactly AcceptNew
        // semantics. For Strict we therefore require, before connecting,
        // that known_hosts already contains an entry for this host, so an
        // unknown host is rejected instead of being silently trusted.
        // A *changed* key is rejected by the library check in both modes.
        let check_method = match config.host_key_check {
            HostKeyCheck::Strict => {
                let path = config.known_hosts_path.as_ref().ok_or_else(|| {
                    SshError::AuthenticationFailed {
                        user: config.username.clone(),
                        reason: "Strict host key checking requires known_hosts path".to_string(),
                    }
                })?;
                if !known_hosts_has_entry(path, &config.host, config.port) {
                    return Err(SshError::HostKeyVerification {
                        host: config.host.clone(),
                    });
                }
                ServerCheckMethod::with_known_hosts_file(&path.to_string_lossy())
            }
            HostKeyCheck::AcceptNew => {
                let path = config.known_hosts_path.as_ref().ok_or_else(|| {
                    SshError::AuthenticationFailed {
                        user: config.username.clone(),
                        reason: "AcceptNew host key checking requires known_hosts path"
                            .to_string(),
                    }
                })?;
                // Make sure the file (and its directory) exist so the new
                // key can actually be recorded for future connections.
                ensure_known_hosts_file(path).map_err(|e| SshError::AuthenticationFailed {
                    user: config.username.clone(),
                    reason: format!("Cannot create known_hosts file: {}", e),
                })?;
                ServerCheckMethod::with_known_hosts_file(&path.to_string_lossy())
            }
            HostKeyCheck::None => {
                tracing::warn!("Host key verification disabled - INSECURE, only use for testing");
                ServerCheckMethod::NoCheck
            }
        };

        if config.timeout.is_zero() {
            return Err(ConnectionError::InvalidConfig(
                "connection timeout must be greater than zero".to_string(),
            )
            .into());
        }
        let client = tokio::time::timeout(
            config.timeout,
            Client::connect(socket_addr, &config.username, auth_method, check_method),
        )
        .await
        .map_err(|_| SshError::from(ConnectionError::Timeout(config.timeout)))?
        .map_err(|e| SshError::AuthenticationFailed {
            user: config.username.clone(),
            reason: e.to_string(),
        })?;

        tracing::info!("SSH authentication successful for user {}", config.username);

        self.client = Some(client);
        self.config = Some(config.clone());
        Ok(())
    }

    /// Check if connected
    pub fn is_connected(&self) -> bool {
        self.client
            .as_ref()
            .map(|c| !c.is_closed())
            .unwrap_or(false)
    }

    /// Get the current configuration
    pub fn config(&self) -> Option<&SshConfig> {
        self.config.as_ref()
    }

    /// Disconnect from remote host
    pub async fn disconnect(&mut self) -> Result<(), SshError> {
        // Stop all active forwards first
        let forward_ids: Vec<Uuid> = {
            let forwards = self.forwards.read().await;
            forwards.keys().cloned().collect()
        };

        for id in forward_ids {
            let mut forwards = self.forwards.write().await;
            if let Some((_, abort_handle)) = forwards.remove(&id) {
                abort_handle.abort();
            }
        }

        if let Some(client) = self.client.take() {
            client
                .disconnect()
                .await
                .map_err(|e| SshError::CommandExecution(format!("Disconnect failed: {}", e)))?;
            tracing::info!("Disconnected from SSH server");
        }
        self.config = None;
        Ok(())
    }

    /// Get reference to inner client
    pub(crate) fn inner(&self) -> Option<&Client> {
        self.client.as_ref()
    }
}

/// Does `known_hosts` contain an entry that could match `host`/`port`?
///
/// Handles plain hostnames, `[host]:port` forms, comma-separated pattern
/// lists, `*`/`?` wildcards and `!negated` patterns. Hashed entries
/// (`|1|...`, OpenSSH `HashKnownHosts`) cannot be matched without the key,
/// so their presence counts as a possible match and the library's own check
/// makes the final decision.
fn known_hosts_has_entry(path: &Path, host: &str, port: u16) -> bool {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return false;
    };
    let bracketed = format!("[{}]:{}", host, port);
    contents.lines().any(|line| {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return false;
        }
        let mut fields = line.split_whitespace();
        let Some(hosts_field) = fields.next() else {
            return false;
        };
        // Marker lines: `@cert-authority <patterns> <key>` / `@revoked ...`.
        // A cert-authority entry does not pin this host's key, and a revoked
        // entry must not count as trust, so skip both.
        if hosts_field.starts_with('@') {
            return false;
        }
        if hosts_field.starts_with("|1|") {
            return true;
        }
        let mut matched = false;
        for pattern in hosts_field.split(',') {
            if let Some(negated) = pattern.strip_prefix('!') {
                if glob_match(negated, host) || negated == bracketed {
                    return false;
                }
            } else if pattern == bracketed || glob_match(pattern, host) {
                matched = true;
            }
        }
        matched
    })
}

/// Minimal glob matcher for known_hosts patterns (`*` and `?`).
fn glob_match(pattern: &str, value: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let value: Vec<char> = value.chars().collect();
    glob_match_inner(&pattern, &value)
}

fn glob_match_inner(pattern: &[char], value: &[char]) -> bool {
    match pattern.first() {
        None => value.is_empty(),
        Some('*') => {
            // Collapse consecutive stars, then try every split.
            let rest = &pattern[pattern.iter().take_while(|c| **c == '*').count()..];
            (0..=value.len()).any(|i| glob_match_inner(rest, &value[i..]))
        }
        Some('?') => {
            !value.is_empty() && glob_match_inner(&pattern[1..], &value[1..])
        }
        Some(c) => {
            value.first() == Some(c) && glob_match_inner(&pattern[1..], &value[1..])
        }
    }
}

/// Create the known_hosts file (0600 on Unix) and parent directory if needed,
/// without truncating an existing file.
fn ensure_known_hosts_file(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    drop(options.open(path)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_known_hosts(contents: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "russh-known-hosts-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn strict_requires_existing_entry() {
        let path = temp_known_hosts("example.com ssh-ed25519 AAAA\n[other.com]:2222 ssh-rsa BBBB\n");
        assert!(known_hosts_has_entry(&path, "example.com", 22));
        assert!(known_hosts_has_entry(&path, "other.com", 2222));
        assert!(!known_hosts_has_entry(&path, "unknown.com", 22));
        std::fs::remove_file(&path).ok();

        let missing = std::env::temp_dir().join(format!("russh-missing-{}", uuid::Uuid::new_v4()));
        assert!(!known_hosts_has_entry(&missing, "example.com", 22));
    }

    #[test]
    fn known_hosts_patterns() {
        let path = temp_known_hosts(
            "*.example.com,!bad.example.com ssh-ed25519 AAAA\n@cert-authority ca.example.com ssh-rsa BBBB\n",
        );
        assert!(known_hosts_has_entry(&path, "good.example.com", 22));
        assert!(!known_hosts_has_entry(&path, "bad.example.com", 22));
        assert!(!known_hosts_has_entry(&path, "ca.example.com", 22));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn ensure_known_hosts_creates_file() {
        let dir = std::env::temp_dir().join(format!("russh-kh-{}", uuid::Uuid::new_v4()));
        let path = dir.join("known_hosts");
        ensure_known_hosts_file(&path).unwrap();
        assert!(path.exists());
        // Second call must not truncate.
        std::fs::write(&path, "example.com ssh-ed25519 AAAA\n").unwrap();
        ensure_known_hosts_file(&path).unwrap();
        assert!(known_hosts_has_entry(&path, "example.com", 22));
        std::fs::remove_dir_all(&dir).ok();
    }
}
