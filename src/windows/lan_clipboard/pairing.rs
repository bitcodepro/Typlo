//! A short-lived invitation. The code is a random 128-bit key, never sent on
//! the LAN or written to the profile. Only public certificates are exchanged.
//! Transfers still require the existing mutually authenticated TLS connection.
use super::{Identity, Peer, adapters, fingerprint, invalid, local_address, trust};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::{
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

const PORT: u16 = super::PORT + 1;
// Use distinct headers so a two-message preview cannot commit half a pair.
const REQUEST: &[u8; 8] = b"TYPAIR11";
const RESPONSE: &[u8; 8] = b"TYPAIR12";
const CONFIRM: &[u8; 8] = b"TYPAIR13";
const SAVED: &[u8; 8] = b"TYPAIR14";
const RECEIPT: &[u8; 8] = b"TYPAIR15";
// No delay on success. Space out retransmissions so a short burst of
// packet loss or a slow first profile write cannot exhaust all attempts.
const REPLY_WINDOWS_MS: [u64; 7] = [250, 350, 500, 750, 1000, 1500, 2000];
const MAX_PACKET: usize = 1400;
const POLL: Duration = Duration::from_millis(100);
pub const LIFETIME: Duration = Duration::from_secs(120);

pub struct Invitation {
    socket: UdpSocket,
    key: [u8; 16],
    expires: Instant,
}

impl Invitation {
    pub fn open() -> io::Result<Self> {
        Self::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, PORT))
    }

    fn bind(address: SocketAddrV4) -> io::Result<Self> {
        let socket = UdpSocket::bind(address)?;
        socket.set_read_timeout(Some(POLL))?;
        Ok(Self {
            socket,
            key: super::jobs::random_id()?,
            expires: Instant::now() + LIFETIME,
        })
    }

    pub fn code(&self) -> String {
        self.key
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| format!("{:02X}{:02X}", chunk[0], chunk[1]))
            .collect::<Vec<_>>()
            .join("-")
    }

    pub fn accept(self, profile: &Path, cancel: &AtomicBool) -> io::Result<()> {
        let saved = Peer::load(profile)?;
        let identity = if saved.is_some() {
            Identity::load(profile)?
        } else {
            unpaired_identity(profile)?
        };
        let mut buffer = [0; MAX_PACKET + 1];
        // A broadcast can arrive through multiple interfaces. Keep a bounded
        // set of replies so a later adapter cannot invalidate the first one.
        let mut pending = Vec::<Challenge>::new();
        while Instant::now() < self.expires && !cancel.load(Ordering::Acquire) {
            let Some((data, from)) = receive(&self.socket, &mut buffer)? else {
                continue;
            };
            if cancel.load(Ordering::Acquire) || Instant::now() >= self.expires {
                break;
            }
            if let Some(payload) = verify(&self.key, REQUEST, &[], data) {
                let Some(cert) = payload.get(16..) else {
                    continue;
                };
                if cert.is_empty()
                    || cert == identity.certificate
                    || saved.as_ref().is_some_and(|peer| peer.certificate != cert)
                    || pending.first().is_some_and(|p| p.peer.certificate != cert)
                {
                    continue;
                }
                let response = packet(
                    &self.key,
                    RESPONSE,
                    &fingerprint(data),
                    &identity.certificate,
                )?;
                pending.retain(|p| p.from != from);
                if pending.len() >= 16 {
                    pending.remove(0);
                }
                self.socket.send_to(&response, from)?;
                pending.push(Challenge {
                    peer: Peer {
                        certificate: cert.to_vec(),
                        address: Some(*from.ip()),
                    },
                    from,
                    proof: fingerprint(&response),
                });
                continue;
            }
            let Some(candidate) = pending
                .iter()
                .find(|p| p.matches(&self.key, CONFIRM, from, data))
            else {
                continue;
            };
            // Allow a new code to finish a previously interrupted handshake,
            // but never replace an existing certificate or its saved address.
            if saved.is_some() {
                if Peer::load(profile)? != saved {
                    return Err(invalid("The paired computer changed"));
                }
            } else {
                trust::save_new_peer(profile, &candidate.peer)?;
            }
            return self.finish(candidate, cancel);
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Pairing code expired or cancelled",
        ))
    }

    fn finish(&self, candidate: &Challenge, cancel: &AtomicBool) -> io::Result<()> {
        let saved = packet(&self.key, SAVED, &[], &candidate.proof)?;
        let mut buffer = [0; MAX_PACKET + 1];
        let deadline = Instant::now()
            + REPLY_WINDOWS_MS
                .into_iter()
                .map(|ms| Duration::from_millis(ms) + POLL)
                .sum::<Duration>();
        self.socket.send_to(&saved, candidate.from)?;
        while Instant::now() < deadline && !cancel.load(Ordering::Acquire) {
            let Some((data, from)) = receive(&self.socket, &mut buffer)? else {
                continue;
            };
            if candidate.matches(&self.key, RECEIPT, from, data) {
                return Ok(());
            }
            if candidate.matches(&self.key, CONFIRM, from, data) {
                // A repeated confirmation only needs a reply, never another write.
                self.socket.send_to(&saved, from)?;
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            crate::locale::text(
                "rust.lan.noReceipt",
                "Saved locally. If the other PC timed out, show a new code for the same computer.",
            ),
        ))
    }
}

struct Challenge {
    peer: Peer,
    from: SocketAddrV4,
    proof: [u8; 32],
}

impl Challenge {
    fn matches(&self, key: &[u8; 16], kind: &[u8; 8], from: SocketAddrV4, data: &[u8]) -> bool {
        from == self.from && verify(key, kind, &[], data) == Some(self.proof.as_slice())
    }
}

fn unpaired_identity(profile: &Path) -> io::Result<Identity> {
    if Peer::load(profile)?.is_some() {
        return Err(invalid("Unpair the current computer first"));
    }
    Identity::get_or_create(profile)
}

fn parse(code: &str) -> io::Result<[u8; 16]> {
    let digits: String = code
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && *c != '-')
        .collect();
    if digits.len() != 32 || !digits.is_ascii() {
        return Err(invalid("Enter the 32 digits from the other computer"));
    }
    let mut key = [0; 16];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&digits[2 * i..2 * i + 2], 16)
            .map_err(|_| invalid("Invalid pairing code"))?;
    }
    Ok(key)
}

pub fn join(profile: &Path, code: &str, address: &str, cancel: &AtomicBool) -> io::Result<()> {
    let key = parse(code)?;
    let targets = match trust::parse_address(address)? {
        Some(ip) => vec![SocketAddrV4::new(ip, PORT)],
        None => adapters::broadcasts()
            .unwrap_or_default()
            .into_iter()
            .map(|(_, broadcast)| SocketAddrV4::new(broadcast, PORT))
            .chain([SocketAddrV4::new(Ipv4Addr::BROADCAST, PORT)])
            .collect(),
    };
    exchange(profile, key, &targets, cancel)
}

fn exchange(
    profile: &Path,
    key: [u8; 16],
    targets: &[SocketAddrV4],
    cancel: &AtomicBool,
) -> io::Result<()> {
    let identity = unpaired_identity(profile)?;
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_broadcast(true)?;
    socket.set_read_timeout(Some(POLL))?;
    // Bind all replies to this attempt, even on a retry with the same code.
    let nonce = super::jobs::random_id()?;
    let payload = [nonce.as_slice(), &identity.certificate].concat();
    let request = packet(&key, REQUEST, &[], &payload)?;
    let expected = fingerprint(&request);
    let (response, from) = round_trip(&socket, targets, &request, cancel, |data| {
        verify(&key, RESPONSE, &expected, data).is_some()
    })?;
    let cert = verify(&key, RESPONSE, &expected, &response)
        .ok_or_else(|| invalid("Invalid pairing response"))?;
    if cert == identity.certificate {
        return Err(invalid("Cannot pair this computer with itself"));
    }
    let peer = Peer {
        certificate: cert.to_vec(),
        address: Some(*from.ip()),
    };
    let staged = trust::StagedPeer::prepare(profile, &peer)?;
    let proof = fingerprint(&response);
    let confirm = packet(&key, CONFIRM, &[], &proof)?;
    round_trip(&socket, &[from], &confirm, cancel, |data| {
        verify(&key, SAVED, &[], data) == Some(proof.as_slice())
    })?;
    staged.commit(profile)?;
    let receipt = packet(&key, RECEIPT, &[], &proof)?;
    // Both peers are durable. A lost receipt must not undo either one.
    for _ in 0..2 {
        let _ = socket.send_to(&receipt, from);
    }
    Ok(())
}

fn round_trip(
    socket: &UdpSocket,
    targets: &[SocketAddrV4],
    outgoing: &[u8],
    cancel: &AtomicBool,
    accepts: impl Fn(&[u8]) -> bool,
) -> io::Result<(Vec<u8>, SocketAddrV4)> {
    let mut buffer = [0; MAX_PACKET + 1];
    let mut sent = false;
    let mut last_error = None;
    for window in REPLY_WINDOWS_MS {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        for target in targets {
            match socket.send_to(outgoing, target) {
                Ok(_) => sent = true,
                Err(error) => last_error = Some(error),
            }
        }
        let until = Instant::now() + Duration::from_millis(window);
        while Instant::now() < until && !cancel.load(Ordering::Acquire) {
            if let Some((data, from)) = receive(socket, &mut buffer)?
                && (outgoing.starts_with(REQUEST) || targets.contains(&from))
                && accepts(data)
                && !cancel.load(Ordering::Acquire)
            {
                return Ok((data.to_vec(), from));
            }
        }
    }
    if !sent && let Some(error) = last_error {
        return Err(error);
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        if outgoing.starts_with(REQUEST) {
            "No pairing response. Check the code or enter the private IPv4 address."
        } else {
            crate::locale::text(
                "rust.lan.noCommit",
                "Pairing was not confirmed. Retry with a code from the same computer.",
            )
        },
    ))
}

fn receive<'a>(
    socket: &UdpSocket,
    buffer: &'a mut [u8],
) -> io::Result<Option<(&'a [u8], SocketAddrV4)>> {
    match socket.recv_from(buffer) {
        Ok((size, SocketAddr::V4(from))) if size <= MAX_PACKET && local_address(*from.ip()) => {
            Ok(Some((&buffer[..size], from)))
        }
        Ok(_) => Ok(None),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::ConnectionReset
            ) || e.raw_os_error() == Some(10040) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn packet(key: &[u8; 16], kind: &[u8; 8], binding: &[u8], cert: &[u8]) -> io::Result<Vec<u8>> {
    let mut data = [kind.as_slice(), cert].concat();
    if data.len() + 32 > MAX_PACKET {
        return Err(invalid("Certificate too large"));
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("fixed key");
    mac.update(binding);
    mac.update(&data);
    data.extend_from_slice(&mac.finalize().into_bytes());
    Ok(data)
}

fn verify<'a>(key: &[u8; 16], kind: &[u8; 8], binding: &[u8], data: &'a [u8]) -> Option<&'a [u8]> {
    if data.len() <= 40 || !data.starts_with(kind) {
        return None;
    }
    let (body, tag) = data.split_at(data.len() - 32);
    let mut mac = Hmac::<Sha256>::new_from_slice(key).ok()?;
    mac.update(binding);
    mac.update(body);
    mac.verify_slice(tag).ok()?;
    Some(&body[8..])
}

#[cfg(test)]
pub(super) fn pair_local(a: &Path, b: &Path) {
    let invite = Invitation::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    let SocketAddr::V4(address) = invite.socket.local_addr().unwrap() else {
        unreachable!()
    };
    let key = parse(&invite.code().to_lowercase()).unwrap();
    let cancel = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| invite.accept(a, &cancel));
        let result = exchange(b, key, &[address], &cancel);
        if result.is_err() {
            cancel.store(true, Ordering::Release);
        }
        worker.join().unwrap().unwrap();
        result.unwrap();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    // Relay the real UDP exchange through a loopback socket so loss is
    // deterministic and unrelated to the machine's LAN or firewall.
    fn through_relay(
        a: &Path,
        b: &Path,
        mut drop_packet: impl FnMut(&[u8]) -> bool + Send,
    ) -> (io::Result<()>, io::Result<()>) {
        let localhost = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);
        let invite = Invitation::bind(localhost).unwrap();
        let host = invite.socket.local_addr().unwrap();
        let key = parse(&invite.code()).unwrap();
        let relay = UdpSocket::bind(localhost).unwrap();
        relay.set_read_timeout(Some(POLL)).unwrap();
        let SocketAddr::V4(address) = relay.local_addr().unwrap() else {
            unreachable!()
        };
        let cancel = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let host_task = scope.spawn(|| invite.accept(a, &cancel));
            scope.spawn(|| {
                let mut client = None;
                let mut buffer = [0; MAX_PACKET + 1];
                while !cancel.load(Ordering::Acquire) {
                    let Some((data, from)) = receive(&relay, &mut buffer).unwrap() else {
                        continue;
                    };
                    let destination = if SocketAddr::V4(from) == host {
                        client.unwrap()
                    } else {
                        client = Some(SocketAddr::V4(from));
                        host
                    };
                    if !drop_packet(data) {
                        relay.send_to(data, destination).unwrap();
                    }
                }
            });
            let joined = exchange(b, key, &[address], &cancel);
            if joined.is_err() {
                cancel.store(true, Ordering::Release);
            }
            let offered = host_task.join();
            cancel.store(true, Ordering::Release);
            (offered.unwrap(), joined)
        })
    }

    #[test]
    fn losing_every_response_leaves_both_profiles_ready_to_retry() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let mut lost = 0;
        let (offered, joined) = through_relay(a.path(), b.path(), |data| {
            if data.starts_with(RESPONSE) {
                lost += 1;
                true
            } else {
                false
            }
        });
        assert!(lost > 0);
        assert_eq!(joined.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(
            Peer::load(a.path()).unwrap().is_none(),
            "inviter saved an unconfirmed peer"
        );
        assert!(Peer::load(b.path()).unwrap().is_none());
        assert!(offered.is_err());
        pair_local(a.path(), b.path());
    }

    #[test]
    fn lost_confirmations_never_commit_a_staged_peer() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let mut lost = 0;
        let (offered, joined) = through_relay(a.path(), b.path(), |data| {
            if data.starts_with(CONFIRM) {
                lost += 1;
                true
            } else {
                false
            }
        });
        assert!(lost > 0);
        assert!(offered.is_err());
        assert_eq!(joined.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(Peer::load(a.path()).unwrap().is_none());
        assert!(Peer::load(b.path()).unwrap().is_none());
    }

    #[test]
    fn a_lost_saved_reply_can_only_be_repaired_by_the_same_peer() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let stranger = tempfile::tempdir().unwrap();
        let (offered, joined) = through_relay(a.path(), b.path(), |data| data.starts_with(SAVED));
        assert!(offered.is_err());
        assert!(joined.is_err());
        let saved = Peer::load(a.path()).unwrap().unwrap();
        assert!(Peer::load(b.path()).unwrap().is_none());
        let (offered, joined) = through_relay(a.path(), stranger.path(), |_| false);
        assert!(offered.is_err() && joined.is_err());
        assert!(Peer::load(stranger.path()).unwrap().is_none());
        pair_local(a.path(), b.path());
        assert!(Peer::load(a.path()).unwrap().unwrap() == saved);
        assert_eq!(
            Peer::load(b.path()).unwrap().unwrap().certificate,
            Identity::load(a.path()).unwrap().certificate
        );
    }

    #[test]
    fn missing_final_receipt_keeps_both_stored_peers() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let (offered, joined) = through_relay(a.path(), b.path(), |data| data.starts_with(RECEIPT));
        joined.unwrap();
        assert_eq!(offered.unwrap_err().kind(), io::ErrorKind::TimedOut);
        for (profile, other) in [(a.path(), b.path()), (b.path(), a.path())] {
            assert_eq!(
                Peer::load(profile).unwrap().unwrap().certificate,
                Identity::load(other).unwrap().certificate
            );
        }
    }

    #[test]
    fn confirmation_must_match_the_response_and_sender() {
        let key = [1; 16];
        let from = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1234);
        let pending = Challenge {
            peer: Peer {
                certificate: vec![2],
                address: Some(*from.ip()),
            },
            from,
            proof: [3; 32],
        };
        let confirm = packet(&key, CONFIRM, &[], &pending.proof).unwrap();
        assert!(pending.matches(&key, CONFIRM, from, &confirm));
        let other = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 4321);
        assert!(!pending.matches(&key, CONFIRM, other, &confirm));
        let stale = packet(&key, CONFIRM, &[], &[4; 32]).unwrap();
        assert!(!pending.matches(&key, CONFIRM, from, &stale));
        assert!(!pending.matches(&key, RECEIPT, from, &confirm));
    }

    #[test]
    fn retries_after_partial_loss_do_not_overwrite_existing_files() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let mut dropped = vec![RESPONSE, CONFIRM, SAVED];
        let mut steps = Vec::new();
        let started = Instant::now();
        let (offered, joined) = through_relay(a.path(), b.path(), |data| {
            steps.push((
                started.elapsed().as_millis(),
                String::from_utf8_lossy(&data[..8]).into_owned(),
            ));
            if let Some(index) = dropped.iter().position(|kind| data.starts_with(*kind)) {
                dropped.remove(index);
                return true;
            }
            false
        });
        assert!(
            offered.is_ok() && joined.is_ok() && dropped.is_empty(),
            "inviter={offered:?} joiner={joined:?} packet types={steps:?}"
        );
        for (profile, other) in [(a.path(), b.path()), (b.path(), a.path())] {
            assert_eq!(
                Peer::load(profile).unwrap().unwrap().certificate,
                Identity::load(other).unwrap().certificate
            );
        }
    }

    #[test]
    fn rejects_wrong_invite_or_reply_for_another_request() {
        let key = [42; 16];
        let reply = packet(&key, RESPONSE, &[1; 32], b"certificate").unwrap();
        assert!(verify(&[43; 16], RESPONSE, &[1; 32], &reply).is_none());
        assert!(verify(&key, RESPONSE, &[2; 32], &reply).is_none());
        assert!(verify(&key, REQUEST, &[], &reply).is_none());
        assert!(parse("123456").is_err());
    }

    #[test]
    fn one_code_pairs_both_profiles_and_cannot_replace_an_existing_peer() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        pair_local(a.path(), b.path());
        for (profile, other) in [(a.path(), b.path()), (b.path(), a.path())] {
            let saved = Peer::load(profile).unwrap().unwrap();
            assert_eq!(
                saved.certificate,
                Identity::load(other).unwrap().certificate
            );
            assert!(trust::save_new_peer(profile, &saved).is_err());
            assert!(unpaired_identity(profile).is_err());
        }
    }
}
