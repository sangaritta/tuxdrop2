//! The live list of nearby devices. `owly browse` reports each device once per
//! run and never says when one leaves, so the send window runs it in rounds
//! and drops a device that stays silent for `MISSED_ROUNDS` of them.

use crate::owly::Device;

/// More than one, because a device now and then fails to answer in time.
const MISSED_ROUNDS: u8 = 2;

struct Entry {
    device: Device,
    heard: bool,
    missed: u8,
}

/// In the order the rows are shown.
#[derive(Default)]
pub struct Nearby(Vec<Entry>);

#[derive(Debug, PartialEq, Eq)]
pub enum Seen {
    New,
    /// Already listed in this row.
    Known(usize),
}

impl Nearby {
    pub fn saw(&mut self, mut device: Device) -> Seen {
        let key = key(&device.address);
        let known = self
            .0
            .iter()
            .position(|e| self::key(&e.device.address) == key);
        let Some(row) = known else {
            self.0.push(Entry {
                device,
                heard: true,
                missed: 0,
            });
            return Seen::New;
        };
        let entry = &mut self.0[row];
        // The id is an AWDL address (with colons) or an mDNS service id. Only
        // the address also reaches a phone whose mDNS stays quiet, so keep it.
        if entry.device.id.contains(':') && !device.id.contains(':') {
            device.id.clone_from(&entry.device.id);
        }
        entry.device = device;
        entry.heard = true;
        Seen::Known(row)
    }

    /// Ends a search round. Returns the rows to remove, last first, so each
    /// index is still right when its turn comes.
    pub fn end_round(&mut self) -> Vec<usize> {
        let mut gone = Vec::new();
        for (row, entry) in self.0.iter_mut().enumerate().rev() {
            entry.missed = if entry.heard { 0 } else { entry.missed + 1 };
            entry.heard = false;
            if entry.missed >= MISSED_ROUNDS {
                gone.push(row);
            }
        }
        for &row in &gone {
            self.0.remove(row);
        }
        gone
    }

    pub fn get(&self, row: usize) -> Option<&Device> {
        self.0.get(row).map(|entry| &entry.device)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}

/// The address without its zone (`%597`), which changes whenever the radio
/// interface is made again.
fn key(address: &str) -> String {
    match (address.split_once('%'), address.rsplit_once(']')) {
        (Some((host, _)), Some((_, port))) => format!("{host}]{port}"),
        _ => address.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: &str, host: &str, zone: u32) -> Device {
        Device {
            id: id.to_owned(),
            name: id.to_owned(),
            address: format!("[{host}%{zone}]:8770"),
        }
    }

    #[test]
    fn a_device_seen_again_keeps_its_row_and_its_awdl_id() {
        let mut nearby = Nearby::default();
        assert_eq!(nearby.saw(device("aa:bb", "fe80::1", 4)), Seen::New);
        assert_eq!(nearby.saw(device("cc:dd", "fe80::2", 4)), Seen::New);
        assert_eq!(nearby.saw(device("5215", "fe80::1", 9)), Seen::Known(0));
        assert_eq!(nearby.get(0).unwrap().id, "aa:bb");
        assert_eq!(nearby.get(0).unwrap().address, "[fe80::1%9]:8770");
    }

    #[test]
    fn a_silent_device_leaves_after_two_rounds() {
        let mut nearby = Nearby::default();
        for host in ["fe80::1", "fe80::2", "fe80::3"] {
            nearby.saw(device(host, host, 4));
        }
        assert!(nearby.end_round().is_empty());
        nearby.saw(device("fe80::2", "fe80::2", 4));
        assert!(nearby.end_round().is_empty(), "one miss is forgiven");
        nearby.saw(device("fe80::2", "fe80::2", 4));
        assert_eq!(nearby.end_round(), [2, 0]);
        assert_eq!(nearby.get(0).unwrap().id, "fe80::2");
        assert!(nearby.get(1).is_none());
    }
}
