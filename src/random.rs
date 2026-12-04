//! Random bytes from the system, without a crate for it: the library
//! keeps its dependencies few.

/// Fills `bytes` from the system's random source. If the source fails,
/// the bytes stay as they were.
#[cfg(unix)]
pub fn fill(bytes: &mut [u8]) {
    use std::io::Read;
    if let Ok(mut random) = std::fs::File::open("/dev/urandom") {
        let _ = random.read_exact(bytes);
    }
}

/// Fills `bytes` from the system's random source. If the source fails,
/// the bytes stay as they were.
#[cfg(windows)]
pub fn fill(bytes: &mut [u8]) {
    // RtlGenRandom: Windows has no /dev/urandom. The function is exported
    // as SystemFunction036 and has been in advapi32 since Windows XP.
    #[link(name = "advapi32")]
    extern "system" {
        #[link_name = "SystemFunction036"]
        fn rtl_gen_random(buffer: *mut u8, length: u32) -> u8;
    }
    for chunk in bytes.chunks_mut(u32::MAX as usize) {
        // SAFETY: the pointer and length describe a live, writable slice.
        unsafe {
            rtl_gen_random(chunk.as_mut_ptr(), chunk.len() as u32);
        }
    }
}
