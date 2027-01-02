//! The supervisor owns the rotating credentials. Only an access grant crosses the pipe.
use super::{AuthError, Login, TokenManager, Tokens, post};
use std::{
    fmt,
    io::{BufRead, Read},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{oneshot, watch};

const MAX_FRAME: u64 = 65536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refresh {
    Wait,
    Due,
    Lost,
}

pub(super) struct Lifetime {
    next: SystemTime,
    pub(super) access: SystemTime,
    pub(super) refresh: SystemTime,
}

impl Lifetime {
    pub(super) fn new(start: SystemTime, access: u64, refresh: u64) -> Result<Self, AuthError> {
        let after = |d| start.checked_add(d).ok_or(AuthError::InvalidTokens);
        Ok(Self {
            next: after(Duration::from_secs(access.min(refresh)) / 2)?,
            access: after(Duration::from_secs(access))?,
            refresh: after(Duration::from_secs(refresh))?,
        })
    }
}

impl Tokens {
    fn valid_for_feed(&self) -> bool {
        self.access.bytes().all(|b| b.is_ascii_graphic())
            && self.refresh.bytes().all(|b| b.is_ascii_graphic())
            // Reserve room for the timestamp and delimiters, even if JSON escapes every byte.
            && self.access.len() <= (MAX_FRAME as usize - 32) / 2
            && self
                .wall
                .access
                .duration_since(UNIX_EPOCH)
                .is_ok_and(|d| u64::try_from(d.as_nanos()).is_ok())
    }
}

impl Login {
    pub fn grant(&self) -> AccessGrant {
        AccessGrant {
            token: self.tokens.access.clone(),
            expires: self.tokens.wall.access,
        }
    }

    pub fn refresh_at(&self, now: SystemTime) -> Refresh {
        if self.failed || now >= self.tokens.wall.refresh || !self.tokens.valid_for_feed() {
            Refresh::Lost
        } else if now >= self.tokens.wall.next {
            Refresh::Due
        } else {
            Refresh::Wait
        }
    }

    /// A transport error can outlast the access grant. Keep the refresh grant until
    /// its own deadline. Anchor deadlines before the request in case the Mac sleeps.
    pub async fn renew(&mut self, now: SystemTime) -> Result<(), AuthError> {
        match self.refresh_at(now) {
            Refresh::Wait => return Ok(()),
            Refresh::Lost => return Err(AuthError::LoginNeeded),
            Refresh::Due => {}
        }
        let result = post(&self.client, &self.base, self.tokens.refresh_body())
            .await
            .and_then(|body| {
                Tokens::parse_at(
                    &body,
                    self.tokens.verifier.clone(),
                    tokio::time::Instant::now(),
                    now,
                )
            });
        match result {
            Ok(tokens) if tokens.valid_for_feed() => {
                self.tokens = tokens;
                Ok(())
            }
            Err(AuthError::Failed) => {
                self.tokens.wall.next = now
                    .checked_add(Duration::from_secs(15))
                    .unwrap_or(self.tokens.wall.refresh);
                Err(AuthError::Failed)
            }
            Ok(_) | Err(_) => {
                self.failed = true;
                Err(AuthError::LoginNeeded)
            }
        }
    }
}

#[derive(Clone)]
pub struct AccessGrant {
    token: String,
    expires: SystemTime,
}

impl fmt::Debug for AccessGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AccessGrant(..)")
    }
}

impl AccessGrant {
    pub fn valid_at(&self, now: SystemTime) -> bool {
        now < self.expires
    }

    pub fn frame(&self) -> Result<Vec<u8>, AuthError> {
        let expiry = self
            .expires
            .duration_since(UNIX_EPOCH)
            .map_err(|_| AuthError::InvalidTokens)?;
        let mut line = serde_json::to_vec(&(expiry.as_nanos(), &self.token))
            .map_err(|_| AuthError::InvalidTokens)?;
        line.push(b'\n');
        Ok(line)
    }

    fn read(input: &mut impl BufRead) -> Result<Option<Self>, AuthError> {
        let mut line = Vec::new();
        let n = input
            .take(MAX_FRAME)
            .read_until(b'\n', &mut line)
            .map_err(|_| AuthError::Failed)?;
        if n == 0 {
            return Ok(None);
        }
        if !line.ends_with(b"\n") {
            return Err(AuthError::InvalidTokens);
        }
        let (expiry, token): (u64, String) =
            serde_json::from_slice(&line).map_err(|_| AuthError::InvalidTokens)?;
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(AuthError::InvalidTokens);
        }
        Ok(Some(Self {
            token,
            expires: UNIX_EPOCH + Duration::from_nanos(expiry),
        }))
    }
}

pub struct Feed {
    current: AccessGrant,
    updates: watch::Receiver<AccessGrant>,
}

impl Feed {
    pub(super) async fn access(&mut self) -> Result<&str, AuthError> {
        // The reader runs independently of the HTTP client's token mutex. A wake can
        // precede its next grant. Stale updates must not restart the grace period.
        const LIMIT: Duration = Duration::from_secs(20);
        {
            let latest = self.updates.borrow_and_update();
            if latest.has_changed() {
                self.current = latest.clone();
            }
        }
        let started = SystemTime::now();
        let deadline = tokio::time::Instant::now() + LIMIT;
        while !self.current.valid_at(SystemTime::now()) {
            let remaining = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .min(LIMIT.saturating_sub(started.elapsed().unwrap_or_default()));
            if remaining.is_zero() {
                return Err(AuthError::LoginNeeded);
            }
            // Check wall time too, since the monotonic timer can pause during sleep.
            let wait = remaining.min(Duration::from_secs(1));
            match tokio::time::timeout(wait, self.updates.changed()).await {
                Ok(Ok(())) => self.current = self.updates.borrow_and_update().clone(),
                Ok(Err(_)) => return Err(AuthError::LoginNeeded),
                Err(_) => continue,
            }
        }
        Ok(&self.current.token)
    }
}

impl TokenManager {
    pub async fn from_reader(mut input: impl BufRead + Send + 'static) -> Result<Self, AuthError> {
        let (ready, first) = oneshot::channel();
        // A blocking read must not hold the client mutex or delay runtime shutdown.
        std::thread::Builder::new()
            .spawn(move || {
                let current = match AccessGrant::read(&mut input) {
                    Ok(Some(grant)) => grant,
                    other => {
                        let _ = ready.send(Err(other.err().unwrap_or(AuthError::LoginNeeded)));
                        return;
                    }
                };
                let (tx, updates) = watch::channel(current.clone());
                if ready.send(Ok(Feed { current, updates })).is_err() {
                    return;
                }
                loop {
                    match AccessGrant::read(&mut input) {
                        Ok(Some(next)) => {
                            if tx.send(next).is_err() {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(_) => {
                            use std::io::Write as _;
                            let _ = writeln!(std::io::stderr(), "invalid access token frame");
                            break;
                        }
                    }
                }
            })
            .map_err(|_| AuthError::Failed)?;
        let mut feed = first.await.map_err(|_| AuthError::Failed)??;
        feed.access().await?;
        Ok(Self::Fed(feed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use tokio::time::Instant;

    #[tokio::test]
    async fn fed_access_uses_latest_even_after_eof_and_never_refreshes() {
        let expires = SystemTime::now() + Duration::from_secs(60);
        let grant = |token: &str| AccessGrant {
            token: token.into(),
            expires,
        };
        let first = grant("first");
        let mut frames = first.frame().expect("frame");
        assert!(!format!("{first:?}").contains("first"));
        assert_eq!(
            AccessGrant::read(&mut frames.as_slice())
                .expect("read")
                .expect("first")
                .token,
            "first"
        );
        frames.extend(grant("middle").frame().expect("frame"));
        frames.extend(grant("last").frame().expect("frame"));
        let mut manager = TokenManager::from_reader(Cursor::new(frames))
            .await
            .expect("feed");
        assert_eq!(format!("{manager:?}"), "TokenManager(..)");
        let TokenManager::Fed(feed) = &mut manager else {
            panic!("unexpected OAuth client")
        };
        // Wait for the writer to close without consuming the last update.
        tokio::time::timeout(Duration::from_secs(5), async {
            while !feed.updates.is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("reader EOF");
        let later = Instant::now() + Duration::from_secs(7200);
        assert_eq!(manager.access(later).await, Ok("last"));
        assert_eq!(manager.access(later).await, Ok("last"));
        let TokenManager::Fed(feed) = &mut manager else {
            panic!("unexpected OAuth client")
        };
        feed.current.expires = SystemTime::now();
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(100), feed.access())
                .await
                .expect("immediate EOF"),
            Err(AuthError::LoginNeeded)
        );
    }

    #[tokio::test]
    async fn feed_rejects_invalid_or_expired_frames_without_echo() {
        for line in [
            "secret\n",
            "[999,\"secret\"]",
            "[9,\"secret word\"]\n",
            "[1,\"\"]\n",
        ] {
            let err = TokenManager::from_reader(line.as_bytes())
                .await
                .expect_err("malformed");
            assert_eq!(err, AuthError::InvalidTokens);
            assert!(!format!("{err:?} {err}").contains("secret"));
        }
        let expired = TokenManager::from_reader(&b"[1,\"secret\"]\n"[..])
            .await
            .expect_err("expired");
        assert_eq!(expired, AuthError::LoginNeeded);
        let empty = TokenManager::from_reader(&b""[..])
            .await
            .expect_err("empty");
        assert_eq!(empty, AuthError::LoginNeeded);
    }

    #[tokio::test]
    async fn expired_feed_waits_for_latest_valid_update_only_while_open() {
        let grant = |token: &str, remaining| AccessGrant {
            token: token.into(),
            expires: SystemTime::now() + Duration::from_secs(remaining),
        };
        let expired = grant("expired", 0);
        let (tx, updates) = watch::channel(expired.clone());
        let mut manager = TokenManager::Fed(Feed {
            current: expired,
            updates,
        });
        let pending = manager.access(Instant::now());
        tokio::pin!(pending);
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut pending)
                .await
                .is_err()
        );
        tx.send(grant("also-expired", 0)).expect("stale update");
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut pending)
                .await
                .is_err()
        );
        tx.send(grant("valid", 60)).expect("first");
        tx.send(grant("latest", 60)).expect("newest");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), pending)
                .await
                .expect("prompt"),
            Ok("latest")
        );
    }

    #[tokio::test]
    async fn expired_initial_frame_can_be_replaced_before_login() {
        use std::io::{BufReader, Write};
        let (input, mut writer) = std::io::pipe().expect("pipe");
        writer
            .write_all(b"[1,\"expired\"]\n")
            .expect("expired frame");
        let login = TokenManager::from_reader(BufReader::new(input));
        tokio::pin!(login);
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut login)
                .await
                .is_err()
        );
        let grant = Login::for_tests("current").grant();
        writer
            .write_all(&grant.frame().expect("frame"))
            .expect("valid frame");
        let mut manager = tokio::time::timeout(Duration::from_secs(1), login)
            .await
            .expect("ready")
            .expect("grant");
        assert_eq!(manager.access(Instant::now()).await, Ok("current"));
    }

    #[tokio::test]
    async fn expired_feed_stops_waiting_at_http_timeout() {
        let current = AccessGrant {
            token: "expired".into(),
            expires: UNIX_EPOCH,
        };
        let (_tx, updates) = watch::channel(current.clone());
        let mut feed = Feed { current, updates };
        let start = Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(22), feed.access())
            .await
            .expect("bounded");
        assert_eq!(result, Err(AuthError::LoginNeeded));
        assert!(start.elapsed() >= Duration::from_secs(19));
    }
}
