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
const REQUEST: &[u8; 8] = b"TYPAIR01";
const RESPONSE: &[u8; 8] = b"TYPAIR02";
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
        let identity = unpaired_identity(profile)?;
        let mut buffer = [0; MAX_PACKET + 1];
        while Instant::now() < self.expires && !cancel.load(Ordering::Acquire) {
            let Some((data, from)) = receive(&self.socket, &mut buffer)? else {
                continue;
            };
            let Some(cert) = verify(&self.key, REQUEST, &[], data) else {
                continue;
            };
            let response = packet(
                &self.key,
                RESPONSE,
                &fingerprint(cert),
                &identity.certificate,
            )?;
            if cancel.load(Ordering::Acquire) || Instant::now() >= self.expires {
                break;
            }
            remember(profile, &identity, cert, *from.ip())?;
            // A lost datagram must not require a second pairing. Only answer
            // identical authenticated requests briefly, never a second peer.
            let request = data.to_vec();
            self.socket.send_to(&response, from)?;
            let until = Instant::now() + Duration::from_millis(950);
            while Instant::now() < until && !cancel.load(Ordering::Acquire) {
                if let Ok(Some((repeat, source))) = receive(&self.socket, &mut buffer)
                    && source == from
                    && repeat == request
                {
                    let _ = self.socket.send_to(&response, source);
                }
            }
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Pairing code expired or cancelled",
        ))
    }
}

fn unpaired_identity(profile: &Path) -> io::Result<Identity> {
    if Peer::load(profile)?.is_some() {
        return Err(invalid("Unpair the current computer first"));
    }
    Identity::get_or_create(profile)
}

fn remember(profile: &Path, local: &Identity, certificate: &[u8], ip: Ipv4Addr) -> io::Result<()> {
    if certificate == local.certificate || !local_address(ip) {
        return Err(invalid("Invalid pairing response"));
    }
    let peer = Peer {
        certificate: certificate.to_vec(),
        address: Some(ip),
    };
    trust::save_new_peer(profile, &peer)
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
    let request = packet(&key, REQUEST, &[], &identity.certificate)?;
    let expected = fingerprint(&identity.certificate);
    let mut buffer = [0; MAX_PACKET + 1];
    for _ in 0..5 {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        for target in targets {
            let _ = socket.send_to(&request, target);
        }
        let until = Instant::now() + Duration::from_millis(350);
        while Instant::now() < until && !cancel.load(Ordering::Acquire) {
            if let Some((data, from)) = receive(&socket, &mut buffer)?
                && let Some(cert) = verify(&key, RESPONSE, &expected, data)
                && !cancel.load(Ordering::Acquire)
            {
                return remember(profile, &identity, cert, *from.ip());
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "No pairing response. Check the code or enter the private IPv4 address.",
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
        cancel.store(true, Ordering::Release);
        result.unwrap();
        worker.join().unwrap().unwrap();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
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
