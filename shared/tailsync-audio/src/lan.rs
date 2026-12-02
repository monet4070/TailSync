use anyhow::{bail, ensure, Result};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct LanPath {
    pub local: Ipv4Addr,
    pub remote: Ipv4Addr,
    pub index: u32,
}
fn private(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_link_local()
}
#[cfg(target_os = "macos")]
fn physical(iface: &if_addrs::Interface) -> bool {
    iface.name.starts_with("en") && iface.name[2..].chars().all(|c| c.is_ascii_digit())
}
#[cfg(target_os = "windows")]
fn physical(iface: &if_addrs::Interface) -> bool {
    use windows::Win32::NetworkManagement::IpHelper::{GetIfEntry2, MIB_IF_ROW2};
    let mut row = MIB_IF_ROW2 {
        InterfaceIndex: iface.index.unwrap_or(0),
        ..Default::default()
    };
    unsafe {
        GetIfEntry2(&mut row).0 == 0
            && matches!(row.Type, 6 | 71)
            && row.InterfaceAndOperStatusFlags._bitfield & 1 != 0
    }
}
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn physical(_: &if_addrs::Interface) -> bool {
    false
}
impl LanPath {
    pub fn select_tailscale(remote: Ipv4Addr) -> Result<Self> {
        ensure!(
            is_tailscale(remote),
            "Tailscale media requires a tailnet IPv4 address"
        );
        for iface in if_addrs::get_if_addrs()? {
            if iface.oper_status != if_addrs::IfOperStatus::Up {
                continue;
            }
            if let if_addrs::IfAddr::V4(addr) = iface.addr {
                if is_tailscale(addr.ip) && addr.ip != remote {
                    if let Some(index) = iface.index {
                        return Ok(Self {
                            local: addr.ip,
                            remote,
                            index,
                        });
                    }
                }
            }
        }
        bail!("no active Tailscale IPv4 interface")
    }
    pub fn select(remote: Ipv4Addr) -> Result<Self> {
        ensure!(
            private(remote),
            "audio requires a private on-link IPv4 address"
        );
        for iface in if_addrs::get_if_addrs()? {
            if iface.is_p2p || !physical(&iface) || iface.oper_status != if_addrs::IfOperStatus::Up
            {
                continue;
            }
            if let if_addrs::IfAddr::V4(addr) = iface.addr {
                let mask = u32::from(addr.netmask);
                let host = u32::from(remote) & !mask;
                if private(addr.ip)
                    && addr.ip != remote
                    && u32::from(addr.ip) & mask == u32::from(remote) & mask
                    && host != 0
                    && host != !mask
                {
                    if let Some(index) = iface.index {
                        return Ok(Self {
                            local: addr.ip,
                            remote,
                            index,
                        });
                    }
                }
            }
        }
        bail!("no supported physical IPv4 LAN interface to this peer")
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            &if is_tailscale(self.remote) {
                Self::select_tailscale(self.remote)?
            } else {
                Self::select(self.remote)?
            } == self,
            "audio LAN route changed"
        );
        Ok(())
    }
    pub fn bind(&self) -> Result<UdpSocket> {
        self.validate()?;
        let socket = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )?;
        #[cfg(target_os = "macos")]
        socket.bind_device_by_index_v4(std::num::NonZeroU32::new(self.index))?;
        #[cfg(target_os = "windows")]
        unsafe {
            use std::os::windows::io::AsRawSocket;
            use windows::Win32::Networking::WinSock::{
                setsockopt, IPPROTO_IP, IP_UNICAST_IF, SOCKET,
            };
            let index = self.index.to_be();
            let bytes = std::slice::from_raw_parts((&index as *const u32).cast::<u8>(), 4);
            ensure!(
                setsockopt(
                    SOCKET(socket.as_raw_socket() as usize),
                    IPPROTO_IP.0,
                    IP_UNICAST_IF,
                    Some(bytes)
                ) == 0,
                "cannot bind audio interface"
            );
        }
        socket.set_ttl_v4(if is_tailscale(self.remote) { 64 } else { 1 })?;
        socket.set_nonblocking(true)?;
        socket.bind(&SocketAddrV4::new(self.local, 0).into())?;
        Ok(socket.into())
    }
}
pub fn is_tailscale(ip: Ipv4Addr) -> bool {
    u32::from(ip) & 0xffc0_0000 == 0x6440_0000
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_overlay_public_loopback_and_self() {
        for ip in [
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::new(100, 64, 0, 1),
            Ipv4Addr::new(8, 8, 8, 8),
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::BROADCAST,
        ] {
            assert!(LanPath::select(ip).is_err());
        }
    }
}
