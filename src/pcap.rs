//! Writes the simulated traffic as a real capture that Wireshark can open.

use crate::sim::{Packet, Sim};

const START: u64 = 1_767_225_600; // matches Date in the simulated clock

fn checksum(parts: &[&[u8]]) -> u16 {
    // Every part but the last has even length.
    let mut sum = 0u32;
    for part in parts {
        for pair in part.chunks(2) {
            sum += u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)]) as u32;
            sum = (sum & 0xffff) + (sum >> 16);
        }
    }
    !(sum as u16)
}

fn frame(sim: &Sim, p: &Packet) -> Vec<u8> {
    let (src, dst) = (sim.nodes[p.src].ip, sim.nodes[p.dst].ip);
    // Loopback traffic skips the MTU check, so cap at what IPv4 can express.
    let data = &p.data[..p.data.len().min(65_507)];
    let len = (28 + data.len()) as u16;
    let mut ip = vec![0x45, 0];
    ip.extend(len.to_be_bytes());
    ip.extend((p.id as u16).to_be_bytes());
    ip.extend([0x40, 0, p.ttl, p.proto, 0, 0]);
    ip.extend(src);
    ip.extend(dst);
    let sum = checksum(&[&ip]);
    ip[10..12].copy_from_slice(&sum.to_be_bytes());

    let mut l4 = vec![];
    if p.proto == 1 {
        // Destination unreachable. The JSON detail stands in for the quoted header.
        l4.extend([3, 0, 0, 0, 0, 0, 0, 0]);
        let sum = checksum(&[&l4, data]);
        l4[2..4].copy_from_slice(&sum.to_be_bytes());
    } else {
        let udp_len = (8 + data.len()) as u16;
        l4.extend(p.src_port.to_be_bytes());
        l4.extend(p.port.to_be_bytes());
        l4.extend(udp_len.to_be_bytes());
        l4.extend([0, 0]);
        let ulen = udp_len.to_be_bytes();
        let pseudo = [src[0], src[1], src[2], src[3], dst[0], dst[1], dst[2], dst[3], 0, 17, ulen[0], ulen[1]];
        let sum = match checksum(&[&pseudo, &l4, data]) {
            0 => 0xffff,
            s => s,
        };
        l4[6..8].copy_from_slice(&sum.to_be_bytes());
    }
    [ip, l4, data.to_vec()].concat()
}

pub fn export(sim: &Sim) -> Vec<u8> {
    let mut out = vec![];
    out.extend(0xa1b2c3d4u32.to_le_bytes());
    out.extend(2u16.to_le_bytes());
    out.extend(4u16.to_le_bytes());
    out.extend([0u8; 8]);
    out.extend(65_535u32.to_le_bytes());
    out.extend(101u32.to_le_bytes()); // LINKTYPE_RAW: starts at the IP header
    for (t, packet) in &sim.sent {
        let bytes = frame(sim, packet);
        out.extend(((START + t / 1_000_000) as u32).to_le_bytes());
        out.extend(((t % 1_000_000) as u32).to_le_bytes());
        out.extend((bytes.len() as u32).to_le_bytes());
        out.extend((bytes.len() as u32).to_le_bytes());
        out.extend(bytes);
    }
    out
}
