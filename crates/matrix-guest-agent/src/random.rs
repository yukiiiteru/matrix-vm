use std::{fs::File, io, os::fd::AsRawFd};

use anyhow::{Context, Result, ensure};

#[repr(C)]
struct EntropyPool {
    entropy_count: libc::c_int,
    buf_size: libc::c_int,
    buf: [u8; 32],
}

pub fn reseed(seed_hex: &str) -> Result<()> {
    let pool = EntropyPool {
        entropy_count: 256,
        buf_size: 32,
        buf: decode_seed(seed_hex)?,
    };
    // Linux random.h encodes the fixed header size for the flexible array argument.
    let add_entropy = libc::_IOW::<[libc::c_int; 2]>(u32::from(b'R'), 0x03);
    let reseed_crng = libc::_IO(u32::from(b'R'), 0x07);
    let device = File::open("/dev/urandom").context("open /dev/urandom")?;
    if unsafe { libc::ioctl(device.as_raw_fd(), add_entropy, &raw const pool) } != 0 {
        return Err(io::Error::last_os_error()).context("RNDADDENTROPY");
    }
    // libc's variadic wrapper still needs a placeholder for the argumentless request.
    if unsafe {
        libc::ioctl(
            device.as_raw_fd(),
            reseed_crng,
            std::ptr::null::<libc::c_void>(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error()).context("RNDRESEEDCRNG");
    }
    Ok(())
}

fn decode_seed(hex: &str) -> Result<[u8; 32]> {
    let mut seed = [0; 32];
    ensure!(hex.len() == 2 * seed.len(), "seed_hex must encode 32 bytes");
    faster_hex::hex_decode(hex.as_bytes(), &mut seed)
        .map_err(|_| anyhow::anyhow!("seed_hex contains a non-hexadecimal character"))?;
    Ok(seed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_the_complete_seed_before_using_the_rng() {
        let seed = format!("00aAFf{}", "01".repeat(29));
        let decoded = decode_seed(&seed).unwrap();
        assert_eq!(&decoded[..3], &[0, 0xaa, 0xff]);
        assert_eq!(&decoded[3..], &[1; 29]);
        assert!(decode_seed(&"00".repeat(31)).is_err());
        assert!(decode_seed(&"0g".repeat(32)).is_err());
    }
}
