//! iOS-over-USB transport: a tiny usbmux client.
//!
//! When an iPhone is plugged into Windows, Apple's *Mobile Device Service*
//! listens on `127.0.0.1:27015` and speaks the **usbmux** protocol: a plist
//! control channel that can tunnel a TCP connection to a port *on the phone*.
//! On Linux the same daemon (`usbmuxd`, from libusbmuxd) listens on the Unix
//! socket `/var/run/usbmuxd` instead and speaks the identical protocol; both
//! transports are supported here and produce the same byte pipe.
//! That is exactly how `iproxy` and the official DroidCam client reach iOS
//! devices — DroidCam listens on port 4747 inside the phone, we just need the
//! tunnel.
//!
//! ```text
//! client -> usbmuxd   header(16) + plist {"MessageType":"ListDevices", ...}
//! usbmuxd -> client   header(16) + plist {"DeviceList":[{"DeviceID":1, ...}]}
//! client -> usbmuxd   header(16) + plist {"MessageType":"Connect","DeviceID":1,"PortNumber":htons(4747)}
//! usbmuxd -> client   header(16) + plist {"MessageType":"Result","Number":0}
//! -- from here the socket is a byte pipe to the phone's port 4747 --
//! ```
//!
//! No Apple DLLs are linked: this is plain TCP + a bit of XML.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::net::UnixStream;

/// Where the Windows Apple Mobile Device Service exposes usbmux.
pub const MUX_ADDR: &str = "127.0.0.1:27015";

/// Usbmuxd socket paths on Linux/Unix, in preference order.
#[cfg(unix)]
pub const MUX_SOCKET_PATHS: &[&str] = &["/var/run/usbmuxd", "/run/usbmuxd"];

/// Byte pipe to a port on the phone, regardless of the local transport:
/// TCP to the Windows Apple Mobile Device Service, or a Unix socket to
/// `usbmuxd` on Linux. Timeout/nodelay setters mirror the `TcpStream` API
/// the stream client used historically (nodelay is a no-op for Unix sockets).
pub enum TunnelStream {
    /// TCP connection to `127.0.0.1:27015` (Windows).
    Tcp(TcpStream),
    /// Unix-socket connection to usbmuxd (Linux).
    #[cfg(unix)]
    Unix(UnixStream),
}

impl TunnelStream {
    /// See `TcpStream::set_nodelay`; always succeeds for Unix sockets.
    pub fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        match self {
            TunnelStream::Tcp(s) => s.set_nodelay(nodelay),
            #[cfg(unix)]
            TunnelStream::Unix(_) => Ok(()),
        }
    }

    /// See `TcpStream::set_read_timeout`.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            TunnelStream::Tcp(s) => s.set_read_timeout(timeout),
            #[cfg(unix)]
            TunnelStream::Unix(s) => s.set_read_timeout(timeout),
        }
    }

    /// See `TcpStream::set_write_timeout`.
    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            TunnelStream::Tcp(s) => s.set_write_timeout(timeout),
            #[cfg(unix)]
            TunnelStream::Unix(s) => s.set_write_timeout(timeout),
        }
    }
}

impl Read for TunnelStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            TunnelStream::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            TunnelStream::Unix(s) => s.read(buf),
        }
    }
}

impl Write for TunnelStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            TunnelStream::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            TunnelStream::Unix(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            TunnelStream::Tcp(s) => s.flush(),
            #[cfg(unix)]
            TunnelStream::Unix(s) => s.flush(),
        }
    }
}

/// usbmuxd message type for "payload is a plist".
const MESSAGE_PLIST: u32 = 8;
const HEADER_LEN: usize = 16;
const MAX_PLIST: usize = 1 << 20;

/// True when Apple's usbmux service is listening (i.e. USB iOS is possible).
pub fn available() -> bool {
    #[cfg(unix)]
    if mux_socket().is_some() {
        return true;
    }
    match MUX_ADDR.to_socket_addrs() {
        Ok(mut addrs) => addrs
            .next()
            .map(|addr| TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok())
            .unwrap_or(false),
        Err(_) => false,
    }
}

#[cfg(unix)]
fn mux_socket() -> Option<UnixStream> {
    MUX_SOCKET_PATHS
        .iter()
        .find_map(|path| UnixStream::connect(path).ok())
}

#[cfg(unix)]
fn mux_socket_addr() -> Option<std::path::PathBuf> {
    MUX_SOCKET_PATHS
        .iter()
        .find_map(|path| std::path::Path::new(path).exists().then(|| (*path).into()))
}

fn mux_addr() -> io::Result<SocketAddr> {
    MUX_ADDR
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "no usbmux address"))
}

fn send_plist(stream: &mut TunnelStream, xml: &str) -> io::Result<()> {
    let payload = xml.as_bytes();
    let total = HEADER_LEN + payload.len();
    let mut header = [0u8; HEADER_LEN];
    header[0..4].copy_from_slice(&(total as u32).to_le_bytes());
    header[4..8].copy_from_slice(&1u32.to_le_bytes()); // version
    header[8..12].copy_from_slice(&MESSAGE_PLIST.to_le_bytes());
    header[12..16].copy_from_slice(&7u32.to_le_bytes()); // tag
    stream.write_all(&header)?;
    stream.write_all(payload)?;
    stream.flush()
}

fn read_plist(stream: &mut TunnelStream) -> io::Result<String> {
    let mut header = [0u8; HEADER_LEN];
    stream.read_exact(&mut header)?;
    let total = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if total < HEADER_LEN || total > MAX_PLIST {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("usbmux reply has implausible length {total}"),
        ));
    }
    let mut payload = vec![0u8; total - HEADER_LEN];
    stream.read_exact(&mut payload)?;
    Ok(String::from_utf8_lossy(&payload).into_owned())
}

/// First `<integer>` that follows `<key>key</key>` in a plist.
fn integer_after(xml: &str, key: &str) -> Option<u32> {
    let needle = format!("<key>{key}</key>");
    let start = xml.find(&needle)? + needle.len();
    let rest = &xml[start..];
    let open = rest.find("<integer>")? + "<integer>".len();
    let close = open + rest[open..].find("</integer>")?;
    rest[open..close].trim().parse().ok()
}

fn list_device_id(stream: &mut TunnelStream) -> io::Result<u32> {
    let request = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\
<plist version=\"1.0\"><dict>\
<key>MessageType</key><string>ListDevices</string>\
<key>ClientVersionString</key><string>rustcam</string>\
<key>ProgName</key><string>rustcam</string>\
<key>kLibUSBMuxVersion</key><integer>3</integer>\
</dict></plist>";
    send_plist(stream, request)?;
    let reply = read_plist(stream)?;
    integer_after(&reply, "DeviceID").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "usbmux: no iPhone attached (or not trusted/unlocked)",
        )
    })
}

fn connect_request(stream: &mut TunnelStream, device_id: u32, device_port: u16) -> io::Result<()> {
    // usbmux expects the port in *network* byte order as an integer value.
    let port_swapped = u16::from_be_bytes(device_port.to_le_bytes());
    let request = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\
<plist version=\"1.0\"><dict>\
<key>MessageType</key><string>Connect</string>\
<key>ClientVersionString</key><string>rustcam</string>\
<key>ProgName</key><string>rustcam</string>\
<key>kLibUSBMuxVersion</key><integer>3</integer>\
<key>DeviceID</key><integer>{device_id}</integer>\
<key>PortNumber</key><integer>{port_swapped}</integer>\
</dict></plist>"
    );
    send_plist(stream, &request)?;
    let reply = read_plist(stream)?;
    match integer_after(&reply, "Number") {
        Some(0) => Ok(()),
        Some(code) => Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("usbmux refused the tunnel (result {code}); is DroidCam running on the phone?"),
        )),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "usbmux: malformed Connect reply",
        )),
    }
}

/// Open a byte pipe to `device_port` on the attached iOS device.
///
/// The returned stream is a socket to the phone's port: speak whatever
/// protocol the app on the phone expects (DroidCam's `CMD /v3/...` video
/// protocol) directly over it. On Linux the pipe is the usbmuxd Unix socket
/// (`/var/run/usbmuxd`); on Windows it is TCP to the Apple Mobile Device
/// Service. A missing Unix socket falls back to the TCP service.
pub fn ios_tunnel(device_port: u16, timeout: Duration) -> io::Result<TunnelStream> {
    #[cfg(unix)]
    let unix_stream =
        mux_socket_addr().and_then(|path| UnixStream::connect(&path).ok().map(TunnelStream::Unix));
    #[cfg(unix)]
    if unix_stream.is_some() {
        return finish_tunnel(unix_stream.unwrap(), device_port, timeout);
    }
    let addr = mux_addr()?;
    let stream = TcpStream::connect_timeout(&addr, timeout)?;
    finish_tunnel(TunnelStream::Tcp(stream), device_port, timeout)
}

fn finish_tunnel(
    mut stream: TunnelStream,
    device_port: u16,
    timeout: Duration,
) -> io::Result<TunnelStream> {
    let io_timeout = timeout.max(Duration::from_secs(2));
    stream.set_read_timeout(Some(io_timeout))?;
    stream.set_write_timeout(Some(io_timeout))?;
    stream.set_nodelay(true)?;

    let device_id = list_device_id(&mut stream)?;
    connect_request(&mut stream, device_id, device_port)?;

    // Hand over with no timeout: the caller (stream client) configures its own.
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(None)?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_integer_values() {
        let xml = "<dict><key>MessageType</key><string>Result</string><key>Number</key><integer>0</integer></dict>";
        assert_eq!(integer_after(xml, "Number"), Some(0));
        assert_eq!(integer_after(xml, "DeviceID"), None);
    }

    #[test]
    fn parses_device_id_from_list() {
        let xml = r#"<plist><dict><key>DeviceList</key><array><dict><key>DeviceID</key><integer>1</integer><key>Properties</key><dict><key>DeviceID</key><integer>1</integer></dict></dict></array></dict></plist>"#;
        assert_eq!(integer_after(xml, "DeviceID"), Some(1));
    }

    #[test]
    fn port_is_byte_swapped() {
        // 4747 == 0x128B; usbmux wants the network-order bytes as an integer.
        assert_eq!(u16::from_be_bytes(4747u16.to_le_bytes()), 0x8B12);
        assert_eq!(0x8B12u16, 35602);
    }
}
