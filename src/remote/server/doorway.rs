//! What a connection may use before it has proved who it is: how many
//! handshakes one address may have waiting ([`Doorway`]) and how many bytes
//! a connection may send until its device is admitted ([`Metered`]).
//!
//! Whoever reaches the port gets this far, so both bounds hold without
//! trusting anything the other end says. They are generous for a desktop,
//! whose upgrade request and `Hello` take well under a kilobyte.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// How many handshakes one address may have waiting. A quarter of all of
/// them, so one address can never keep the other desktops out.
pub const PENDING_PER_ADDRESS: usize = 16;

/// The most bytes a connection may send inside TLS until it is admitted: the
/// upgrade request and the `Hello`.
pub const UNPROVEN_BYTES: usize = 16 * 1024;

/// The most bytes the first WebSocket message, the `Hello`, may have.
pub const MAX_HELLO: usize = 4 * 1024;

/// The address as limits count it. IPv6 gives every customer at least a /64
/// to pick addresses from, so its first half is one caller; an IPv4 address
/// written as an IPv6 one, as a dual-stack socket reports it, is itself.
pub fn caller(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(address) => {
            let [a, b, c, d, ..] = address.segments();
            Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0).into()
        }
        v4 => v4,
    }
}

/// The handshakes waiting, all together and by caller.
#[derive(Debug)]
pub struct Doorway {
    all: usize,
    each: usize,
    waiting: Arc<Mutex<HashMap<IpAddr, usize>>>,
}

/// One handshake's place. Dropping it gives the place up.
#[derive(Debug)]
pub struct Place {
    caller: IpAddr,
    waiting: Arc<Mutex<HashMap<IpAddr, usize>>>,
}

impl Doorway {
    /// Room for `all` handshakes, `each` from one caller.
    pub fn new(all: usize, each: usize) -> Self {
        Self {
            all,
            each,
            waiting: Arc::default(),
        }
    }

    /// A place for a connection from `address`, if there is one.
    pub fn enter(&self, address: IpAddr) -> Option<Place> {
        let caller = caller(address);
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        let taken: usize = waiting.values().sum();
        let own = waiting.get(&caller).copied().unwrap_or(0);
        if taken >= self.all || own >= self.each {
            return None;
        }
        waiting.insert(caller, own + 1);
        Some(Place {
            caller,
            waiting: self.waiting.clone(),
        })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(own) = waiting.get_mut(&self.caller) {
            *own -= 1;
            if *own == 0 {
                waiting.remove(&self.caller);
            }
        }
    }
}

/// A stream that fails once more than its allowance was read from it, until
/// [`Metered::lift`]: a bound on all of it together, whatever each reader
/// above has of its own.
#[derive(Debug)]
pub struct Metered<S> {
    inner: S,
    left: Option<usize>,
}

impl<S> Metered<S> {
    pub fn new(inner: S, allowance: usize) -> Self {
        Self {
            inner,
            left: Some(allowance),
        }
    }

    /// The other end is known now: no limit any more.
    pub fn lift(&mut self) {
        self.left = None;
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Metered<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let Some(left) = self.left else {
            return Pin::new(&mut self.inner).poll_read(context, buffer);
        };
        if left == 0 {
            return Poll::Ready(Err(std::io::ErrorKind::InvalidData.into()));
        }
        let mut chunk = [0; 2048];
        let room = left.min(buffer.remaining()).min(chunk.len());
        let mut allowed = ReadBuf::new(&mut chunk[..room]);
        ready!(Pin::new(&mut self.inner).poll_read(context, &mut allowed))?;
        let read = allowed.filled().len();
        buffer.put_slice(allowed.filled());
        self.left = Some(left - read);
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Metered<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(context, bytes)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(context)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(context)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        slices: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(context, slices)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn one_caller_never_takes_every_place() {
        let doorway = Doorway::new(8, 2);
        let stranger: IpAddr = [192, 0, 2, 1].into();
        let first = doorway.enter(stranger).unwrap();
        let _second = doorway.enter(stranger).unwrap();
        assert!(doorway.enter(stranger).is_none(), "its share is used");
        // The same address as a dual-stack socket writes it.
        assert!(doorway.enter("::ffff:192.0.2.1".parse().unwrap()).is_none());
        let _other = doorway.enter([192, 0, 2, 2].into()).unwrap();
        drop(first);
        assert!(doorway.enter(stranger).is_some(), "a place given up");
    }

    #[test]
    fn all_places_together_are_bounded_and_given_back() {
        let doorway = Doorway::new(4, 2);
        let mut places: Vec<Place> = (0..4)
            .map(|n| doorway.enter([192, 0, 2, n].into()).unwrap())
            .collect();
        assert!(doorway.enter([192, 0, 2, 9].into()).is_none());
        places.pop();
        assert!(doorway.enter([192, 0, 2, 9].into()).is_some());
        places.clear();
        assert!(doorway.waiting.lock().unwrap().is_empty(), "forgotten");
    }

    #[test]
    fn a_whole_ipv6_network_is_one_caller() {
        let one: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let same: IpAddr = "2001:db8:1:2:ffff:ffff:ffff:ffff".parse().unwrap();
        let next: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(caller(one), caller(same));
        assert_ne!(caller(one), caller(next));
        let v4: IpAddr = [198, 51, 100, 7].into();
        assert_eq!(caller(v4), v4);
        assert_eq!(caller("::ffff:198.51.100.7".parse().unwrap()), v4);
    }

    #[tokio::test]
    async fn reading_stops_at_the_allowance_until_it_is_lifted() {
        let (mut far, near) = tokio::io::duplex(1024);
        far.write_all(&[7; 100]).await.unwrap();
        let mut near = Metered::new(near, 64);
        let mut read = vec![0; 64];
        near.read_exact(&mut read).await.unwrap();
        assert_eq!(read, [7; 64]);
        assert!(near.read_u8().await.is_err());
        near.lift();
        let mut rest = [0; 36];
        near.read_exact(&mut rest).await.unwrap();
        assert_eq!(rest, [7; 36]);
    }
}
