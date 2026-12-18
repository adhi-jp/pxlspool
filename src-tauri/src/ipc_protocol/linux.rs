use std::env;
use std::fs;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;

use rustix::net::{self, sockopt, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
use rustix::process::{geteuid, Uid};
use serde::{Deserialize, Serialize};

use super::Request;

pub struct Endpoint {
    pub addr: SocketAddrUnix,
    pub uid: Uid,
}

impl Endpoint {
    pub fn current() -> io::Result<Self> {
        let uid = geteuid();
        let root = fs::metadata("/")?;
        let name = endpoint_name(uid, root.dev(), root.ino());
        Ok(Self {
            addr: SocketAddrUnix::new_abstract_name(name.as_bytes())?,
            uid,
        })
    }

    pub fn socket() -> io::Result<OwnedFd> {
        Ok(net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            None,
        )?)
    }

    // Nonblocking so a full listen queue cannot overrun the connection retry deadline.
    pub fn connect(&self) -> io::Result<UnixStream> {
        let socket = Self::socket()?;
        net::connect(&socket, &self.addr)?;
        Ok(UnixStream::from(socket))
    }

    pub fn peer_is_owner(&self, stream: impl AsFd) -> io::Result<bool> {
        // SO_PEERCRED reports kernel-provided credentials of the connected peer.
        Ok(sockopt::socket_peercred(stream)?.uid == self.uid)
    }
}

fn endpoint_name(uid: Uid, root_device: u64, root_inode: u64) -> String {
    format!("pxlspool-{}-{root_device:x}-{root_inode:x}", uid.as_raw())
}

// The display belongs to the local transport, not to the recording command.
#[derive(Deserialize, Serialize)]
pub struct RequestWithDisplay<T> {
    #[serde(flatten)]
    pub request: T,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
}

pub fn display_independent(request: &Request) -> bool {
    matches!(request, Request::Stop | Request::Status | Request::Quit)
}

pub fn encode_request(request: &Request) -> Result<String, String> {
    let display = if display_independent(request) {
        None
    } else {
        match env::var("DISPLAY") {
            Ok(display) => Some(display),
            Err(env::VarError::NotPresent) => None,
            Err(error) => return Err(format!("Could not read DISPLAY: {error}")),
        }
    };
    serde_json::to_string(&RequestWithDisplay { request, display })
        .map_err(|error| format!("Could not create the request: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_status_and_quit_omit_the_display() {
        for request in [Request::Stop, Request::Status, Request::Quit] {
            assert!(display_independent(&request));
            assert_eq!(
                encode_request(&request).unwrap(),
                serde_json::to_string(&request).unwrap()
            );
        }
    }

    #[test]
    fn endpoint_identity_uses_the_effective_uid_and_both_root_metadata_fields() {
        let root = fs::metadata("/").unwrap();
        let uid = geteuid();
        let endpoint = Endpoint::current().unwrap();
        assert_eq!(endpoint.uid, uid);
        let name = endpoint_name(uid, root.dev(), root.ino());
        assert_eq!(endpoint.addr.abstract_name(), Some(name.as_bytes()));
        assert_ne!(
            name,
            endpoint_name(Uid::from_raw(uid.as_raw() ^ 1), root.dev(), root.ino())
        );
        assert_ne!(name, endpoint_name(uid, root.dev() ^ 1, root.ino()));
        assert_ne!(name, endpoint_name(uid, root.dev(), root.ino() ^ 1));
    }
}
