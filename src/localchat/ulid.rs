//! ULIDs: 48-bit milliseconds + 80 random bits, Crockford base32, monotonic
//! within a millisecond so IDs made by one process sort by creation.

use std::sync::Mutex;

use jiff::Timestamp;
use rand::RngCore;

const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

static STATE: Mutex<(i64, u128)> = Mutex::new((-1, 0));

pub(crate) fn new_ulid(now: Timestamp) -> String {
    let ms = now.as_millisecond().max(0);
    let random = {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if st.0 == ms {
            st.1 = (st.1 + 1) & ((1u128 << 80) - 1);
        } else {
            let mut b = [0u8; 16];
            rand::rng().fill_bytes(&mut b[6..]);
            st.0 = ms;
            st.1 = u128::from_be_bytes(b);
        }
        st.1
    };
    let mut v = ((ms as u128) << 80) | random;
    let mut out = [0u8; 26];
    for i in (0..26).rev() {
        out[i] = CROCKFORD[(v & 0x1f) as usize];
        v >>= 5;
    }
    String::from_utf8(out.to_vec()).expect("ascii")
}

pub(crate) fn jitter() -> f64 {
    0.8 + (rand::rng().next_u32() as f64 / u32::MAX as f64) * 0.4
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monotonic_and_sized() {
        let now = Timestamp::now();
        let a = new_ulid(now);
        let b = new_ulid(now);
        assert_eq!(a.len(), 26);
        assert!(b > a);
    }
}
