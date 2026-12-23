//! Random bytes from the OS, for keys, codes and ids.

use std::io::Read;

/// Fills `buf` with cryptographically random bytes from the OS.
pub fn bytes(buf: &mut [u8]) {
    let mut f = std::fs::File::open("/dev/urandom").expect("open /dev/urandom");
    f.read_exact(buf).expect("read /dev/urandom");
}

/// Returns `n` random bytes encoded as lowercase hex (`2*n` chars).
pub fn hex(n: usize) -> String {
    let mut buf = vec![0u8; n];
    bytes(&mut buf);
    crate::hash::hex(&buf)
}
