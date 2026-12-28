//! Lease server for the private test network. Only the fixture knows the
//! location protocol. Bridge independently authenticates each TCP peer.
mod beacon;
use beacon::*;
use plugin_sdk::prelude::*;
use std::{
    collections::BTreeMap,
    io::ErrorKind,
    net::UdpSocket,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[service(key = "fixture.leases", accessor = "leases", version = "1.0", wire)]
trait Leases {
    async fn observed(&self) -> Result<Vec<String>>;
}
#[derive(Clone, Default)]
struct Table(Arc<Mutex<BTreeMap<String, (Instant, Beacon)>>>);
impl Leases for Table {
    async fn observed(&self) -> Result<Vec<String>> {
        Ok(self.0.lock().unwrap().keys().cloned().collect())
    }
}

#[plugin(name = "registry", provide(LeasesService))]
pub fn apply(ctx: &mut Ctx<'_, Setup>) -> StartResult {
    let socket = UdpSocket::bind(ctx.config_text()).map_err(|e| e.to_string())?;
    socket.set_nonblocking(true).map_err(|e| e.to_string())?;
    let entries = Table::default();
    ctx.provide::<LeasesService>(entries.clone())?;
    ctx.interval(
        move || {
            let mut buf = [0; 4096];
            let mut table = entries.0.lock().unwrap();
            table.retain(|_, (last, _)| last.elapsed() < LEASE);
            for _ in 0..256 {
                let (n, remote) = match socket.recv_from(&mut buf) {
                    Ok(message) => message,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e.to_string()),
                };
                let Ok((sequence, notice)) = parse::<(u64, Beacon)>(&buf[..n]) else {
                    continue;
                };
                let role = notice.role.clone();
                table.insert(notice.record.id.clone(), (Instant::now(), notice));
                let peers = table
                    .values()
                    .filter(|(_, row)| row.role != role)
                    .map(|(_, row)| &row.record)
                    .collect::<Vec<_>>();
                let response = bytes((sequence, peers))?;
                socket
                    .send_to(&response, remote)
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        },
        Duration::from_millis(15),
    )?;
    Ok(())
}
