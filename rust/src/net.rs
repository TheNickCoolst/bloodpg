//! Connections over TCP and Unix sockets: accepting them, and waiting for what clients send.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::*};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};

use rustix::event::{EventfdFlags, PollFd, PollFlags, eventfd, poll};
use rustix::io::Errno;
use rustix::net::{
    AddressFamily, RecvFlags, SendFlags, Shutdown, SocketFlags, SocketType, bind, listen, recv, send, shutdown,
    socket_with, sockopt,
};

/// How long a session looks for the next message itself before the system puts it to sleep.
const LOOK: Duration = Duration::from_micros(60);
/// A client that answers within this time after the server went to sleep probably does so again.
const SOON: Duration = Duration::from_micros(250);
/// Connections that wait to be accepted.
const BACKLOG: i32 = 1024;

/// Sessions that are looking, and how many may do that at a time: a quarter of the processors.
static LOOKING: AtomicUsize = AtomicUsize::new(0);
static MOST_LOOKING: LazyLock<usize> =
    LazyLock::new(|| std::thread::available_parallelism().map_or(1, usize::from) / 4);

/// A connection. Others can end it, or wake its session, while that waits for data.
#[derive(Debug)]
pub struct Link {
    fd: OwnedFd,
    /// Over a Unix socket: then falling asleep takes longer than the way to the client and back.
    local: bool,
    /// The session wants to be woken by [`Link::wake`].
    attentive: AtomicBool,
    bell: OnceLock<OwnedFd>,
}

impl From<TcpStream> for Link {
    fn from(s: TcpStream) -> Link {
        Link::new(s.into(), false)
    }
}

impl From<UnixStream> for Link {
    fn from(s: UnixStream) -> Link {
        Link::new(s.into(), true)
    }
}

impl Link {
    fn new(fd: OwnedFd, local: bool) -> Link {
        Link { fd, local, attentive: AtomicBool::new(false), bell: OnceLock::new() }
    }

    /// The session finds the end of the stream with its next read. It can still send.
    pub fn end_input(&self) {
        let _ = shutdown(&self.fd, Shutdown::Read);
    }

    /// From now on, or no longer, [`Link::wake`] interrupts the session while it waits for its client: then reading ends
    /// with `WouldBlock`.
    pub fn listen(&self, on: bool) -> io::Result<()> {
        if on && self.bell.get().is_none() {
            let _ = self.bell.set(eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?);
        }
        self.attentive.store(on, Release);
        Ok(())
    }

    /// There is something for the session beside what its client sends.
    pub fn wake(&self) {
        if let Some(bell) = self.bell.get() {
            let _ = rustix::io::write(bell, &1u64.to_ne_bytes());
        }
    }

    /// Wait for data. False: somebody has called [`Link::wake`].
    fn wait(&self) -> io::Result<bool> {
        let Some(bell) = self.bell.get() else { return Ok(true) };
        let mut fds = [PollFd::new(&self.fd, PollFlags::IN), PollFd::new(bell, PollFlags::IN)];
        match poll(&mut fds, None) {
            Err(Errno::INTR) => return Ok(false),
            Err(e) => return Err(e.into()),
            Ok(_) => {}
        }
        if fds[1].revents().is_empty() {
            return Ok(true);
        }
        let _ = rustix::io::read(bell, &mut [0; 8]);
        Ok(false)
    }
}

/// The side of a connection that its session has.
pub struct Socket {
    link: Arc<Link>,
    /// So many times in a row the next message came soon.
    soon: u8,
    /// Since when the session has nothing to do but to wait, and when something came at last. Clocks take their time,
    /// too, so that nobody asks them twice for a short statement.
    pub since: Instant,
    pub arrived: Instant,
}

impl Socket {
    pub fn new(link: Arc<Link>) -> Socket {
        let now = Instant::now();
        Socket { link, soon: 0, since: now, arrived: now }
    }

    /// The same connection once more, for going on encrypted.
    pub fn again(&self) -> Socket {
        Socket::new(Arc::clone(&self.link))
    }

    /// Falling asleep and being woken takes longer than most statements. For a client that sends one after the other,
    /// it pays off to look for the next one for a moment. `None`: nothing came.
    fn look(&mut self, buf: &mut [u8]) -> Option<io::Result<usize>> {
        if self.soon < 4 || !self.link.local {
            return None;
        }
        if LOOKING.fetch_add(1, Relaxed) >= *MOST_LOOKING {
            LOOKING.fetch_sub(1, Relaxed);
            return None;
        }
        let start = Instant::now();
        let r = loop {
            match recv(&self.link.fd, &mut *buf, RecvFlags::DONTWAIT) {
                Ok((n, _)) => break Some(Ok(n)),
                Err(Errno::AGAIN) if start.elapsed() < LOOK => (0..32).for_each(|_| std::hint::spin_loop()),
                Err(Errno::AGAIN) => break None,
                Err(Errno::INTR) => {}
                Err(e) => break Some(Err(e.into())),
            }
        };
        LOOKING.fetch_sub(1, Relaxed);
        if r.is_none() {
            self.soon = 0;
        }
        r
    }
}

impl Read for Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(r) = self.look(buf) {
            self.arrived = Instant::now();
            return r;
        }
        if self.link.attentive.load(Acquire) && !self.link.wait()? {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let r = recv(&self.link.fd, buf, RecvFlags::empty());
        self.arrived = Instant::now();
        let soon = self.arrived.saturating_duration_since(self.since) < SOON;
        self.soon = if soon { self.soon.saturating_add(1) } else { 0 };
        Ok(r?.0)
    }
}

impl Write for Socket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(send(&self.link.fd, buf, SendFlags::NOSIGNAL)?)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// ---- accepting

/// Where the server waits for clients.
pub enum Listener {
    Tcp(TcpListener),
    /// With the file, which goes away with the server.
    Unix(UnixListener, PathBuf),
}

/// An address at which [`Door::knock`] reaches a listener.
#[derive(Clone, Debug)]
pub enum Door {
    Tcp(SocketAddr),
    Unix(PathBuf),
}

impl Door {
    /// Connect and leave: the thread that accepts connections wakes up.
    pub fn knock(&self) {
        match self {
            Door::Tcp(a) => drop(TcpStream::connect_timeout(a, Duration::from_secs(1))),
            Door::Unix(p) => drop(UnixStream::connect(p)),
        }
    }
}

impl Listener {
    pub fn tcp(addr: SocketAddr) -> io::Result<Listener> {
        let family = if addr.is_ipv4() { AddressFamily::INET } else { AddressFamily::INET6 };
        let s = socket_with(family, SocketType::STREAM, SocketFlags::CLOEXEC, None)?;
        sockopt::set_socket_reuseaddr(&s, true)?;
        bind(&s, &addr)?;
        listen(&s, BACKLOG)?;
        Ok(Listener::Tcp(s.into()))
    }

    /// `DIR/.s.PGSQL.PORT`, where clients of PostgreSQL look for it. `open`: every user of this machine may connect, not
    /// only the one that the server runs as.
    pub fn unix(dir: &Path, port: u16, open: bool) -> io::Result<Listener> {
        let path = dir.join(format!(".s.PGSQL.{port}"));
        let there = std::fs::symlink_metadata(&path);
        if let Ok(m) = there {
            if !m.file_type().is_socket() {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "there is a file in its place"));
            }
            // Whoever left it behind does not answer.
            match UnixStream::connect(&path) {
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => std::fs::remove_file(&path)?,
                Err(e) => return Err(e),
                Ok(_) => return Err(io::Error::new(io::ErrorKind::AddrInUse, "another server is running there")),
            }
        }
        // Until the rights are as they should be, nobody can get in.
        let private = dir.join(format!(".s.PGSQL.{port}.{}", std::process::id()));
        let _ = std::fs::remove_file(&private);
        let l = UnixListener::bind(&private)?;
        let mode = if open { 0o777 } else { 0o700 };
        let ready = std::fs::set_permissions(&private, std::fs::Permissions::from_mode(mode))
            .and_then(|()| std::fs::rename(&private, &path));
        if let Err(e) = ready {
            let _ = std::fs::remove_file(&private);
            return Err(e);
        }
        Ok(Listener::Unix(l, path))
    }

    pub fn accept(&self) -> io::Result<Link> {
        match self {
            Listener::Tcp(l) => {
                let (s, _) = l.accept()?;
                // Small messages are sent at once, and a client that is gone is noticed after a minute or two.
                s.set_nodelay(true)?;
                sockopt::set_socket_keepalive(&s, true)?;
                sockopt::set_tcp_keepidle(&s, Duration::from_secs(60))?;
                sockopt::set_tcp_keepintvl(&s, Duration::from_secs(10))?;
                sockopt::set_tcp_keepcnt(&s, 6)?;
                Ok(s.into())
            }
            Listener::Unix(l, _) => Ok(l.accept()?.0.into()),
        }
    }

    pub fn door(&self) -> io::Result<Door> {
        Ok(match self {
            Listener::Tcp(l) => Door::Tcp(near(l.local_addr()?)),
            Listener::Unix(_, path) => Door::Unix(path.clone()),
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Listener::Unix(_, path) = self {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// An address at which this machine reaches the listener.
fn near(a: SocketAddr) -> SocketAddr {
    let ip = match a.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    SocketAddr::new(ip, a.port())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_is_woken_while_it_waits() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let link = Arc::new(Link::from(server));
        let mut s = Socket::new(Arc::clone(&link));
        link.listen(true).unwrap();
        link.wake();
        let mut buf = [0; 8];
        assert_eq!(s.read(&mut buf).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        client.write_all(b"abc").unwrap();
        assert_eq!(s.read(&mut buf).unwrap(), 3);
        let other = {
            let link = Arc::clone(&link);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                link.wake();
            })
        };
        assert_eq!(s.read(&mut buf).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        other.join().unwrap();
        link.end_input();
        assert_eq!(s.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn the_file_of_a_dead_server_is_replaced_and_that_of_a_living_one_is_not() {
        let dir = std::env::temp_dir().join(format!("bloodpg-net-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".s.PGSQL.1");
        // Bound and closed again without removing the file.
        drop(UnixListener::bind(&path).unwrap());
        let a = Listener::unix(&dir, 1, false).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o700);
        let knock = {
            let door = a.door().unwrap();
            std::thread::spawn(move || door.knock())
        };
        drop(a.accept().unwrap());
        knock.join().unwrap();
        let second = Listener::unix(&dir, 1, false);
        assert_eq!(second.err().map(|e| e.kind()), Some(io::ErrorKind::AddrInUse));
        drop(a);
        assert!(!path.exists());
        std::fs::write(&path, "not a socket").unwrap();
        assert!(Listener::unix(&dir, 1, true).is_err() && path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
