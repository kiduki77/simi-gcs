//! This PC's network adapters and their addresses, for choosing the adapter that faces the
//! vehicles. `if-addrs` asks `GetAdaptersAddresses` on Windows and `getifaddrs` on Linux.

use std::collections::BTreeMap;
use std::io;
use std::net::IpAddr;

use serde::Serialize;
use utoipa::ToSchema;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct NetworkAdapter {
    /// The name the OS shows (`Ethernet 2`, `eth0`).
    pub name: String,
    /// The OS interface index, where it has one.
    pub index: Option<u32>,
    /// The adapter is operationally up.
    pub up: bool,
    pub loopback: bool,
    pub addresses: Vec<AdapterAddress>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct AdapterAddress {
    #[schema(value_type = String)]
    pub ip: IpAddr,
    pub prefix_len: u8,
}

pub fn adapters() -> io::Result<Vec<NetworkAdapter>> {
    let mut by_adapter: BTreeMap<(Option<u32>, String), NetworkAdapter> = BTreeMap::new();
    for interface in if_addrs::get_if_addrs()? {
        let (ip, prefix_len) = match &interface.addr {
            if_addrs::IfAddr::V4(v4) => (IpAddr::V4(v4.ip), v4.prefixlen),
            if_addrs::IfAddr::V6(v6) => (IpAddr::V6(v6.ip), v6.prefixlen),
        };
        let adapter = by_adapter
            .entry((interface.index, interface.name.clone()))
            .or_insert_with(|| NetworkAdapter {
                name: interface.name.clone(),
                index: interface.index,
                up: interface.is_oper_up(),
                loopback: true,
                addresses: Vec::new(),
            });
        adapter.loopback &= interface.is_loopback();
        adapter.addresses.push(AdapterAddress { ip, prefix_len });
    }
    Ok(by_adapter.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_loopback_adapter_is_listed_with_its_address() {
        let adapters = adapters().unwrap();
        let loopback = adapters
            .iter()
            .find(|adapter| {
                adapter
                    .addresses
                    .iter()
                    .any(|address| address.ip == IpAddr::from([127, 0, 0, 1]))
            })
            .expect("127.0.0.1 is on some adapter");
        assert!(loopback.loopback, "{loopback:?}");
        assert!(!loopback.name.is_empty());
    }
}
