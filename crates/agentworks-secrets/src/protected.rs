//! Bytes the service keeps in memory for a long time, such as a service credential a
//! connection signs with on every reconnect. On Linux they get pages of their own,
//! excluded from core dumps and, where the memory-lock limit allows, kept out of swap.
//! On every platform they are zeroed when dropped.
use zeroize::Zeroize;

pub struct Protected {
    inner: Inner,
}

impl Protected {
    pub fn new(bytes: &[u8]) -> Result<Self, String> {
        Ok(Self {
            inner: Inner::new(bytes)?,
        })
    }
    /// Lends the bytes for the length of `f`; copies `f` makes are its to zero.
    pub fn with<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        f(self.inner.bytes())
    }
}

impl std::fmt::Debug for Protected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Protected(..)")
    }
}

#[cfg(target_os = "linux")]
struct Inner {
    ptr: *mut u8,
    len: usize,
    mapped: usize,
    locked: bool,
}
// The mapping is owned by this value alone and only read through shared references.
#[cfg(target_os = "linux")]
unsafe impl Send for Inner {}
#[cfg(target_os = "linux")]
unsafe impl Sync for Inner {}

#[cfg(target_os = "linux")]
impl Inner {
    fn new(bytes: &[u8]) -> Result<Self, String> {
        // SAFETY: sysconf has no preconditions.
        let page = match unsafe { libc::sysconf(libc::_SC_PAGESIZE) } {
            size if size > 0 => size as usize,
            _ => 4096,
        };
        let mapped = bytes.len().max(1).div_ceil(page) * page;
        // SAFETY: a fresh private anonymous mapping; the kernel chooses the address.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                mapped,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err("could not allocate protected memory".into());
        }
        // SAFETY: `ptr` and `mapped` describe the mapping made above.
        if unsafe { libc::madvise(ptr, mapped, libc::MADV_DONTDUMP) } != 0 {
            unsafe { libc::munmap(ptr, mapped) };
            return Err("could not keep protected memory out of core dumps".into());
        }
        // Best effort: RLIMIT_MEMLOCK may be small, and the bytes are still kept out of
        // core dumps and zeroed without it.
        let locked = unsafe { libc::mlock(ptr, mapped) } == 0;
        let ptr = ptr.cast::<u8>();
        // SAFETY: the mapping is at least `bytes.len()` long and does not overlap `bytes`.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len()) };
        Ok(Self {
            ptr,
            len: bytes.len(),
            mapped,
            locked,
        })
    }
    fn bytes(&self) -> &[u8] {
        // SAFETY: the first `len` bytes were written in `new` and live until drop.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
    #[cfg(test)]
    fn address(&self) -> usize {
        self.ptr as usize
    }
}

#[cfg(target_os = "linux")]
impl Drop for Inner {
    fn drop(&mut self) {
        // SAFETY: the mapping made in `new`, unmapped only here.
        unsafe {
            std::slice::from_raw_parts_mut(self.ptr, self.mapped).zeroize();
            if self.locked {
                libc::munlock(self.ptr.cast(), self.mapped);
            }
            libc::munmap(self.ptr.cast(), self.mapped);
        }
    }
}

#[cfg(not(target_os = "linux"))]
struct Inner(zeroize::Zeroizing<Vec<u8>>);

#[cfg(not(target_os = "linux"))]
impl Inner {
    fn new(bytes: &[u8]) -> Result<Self, String> {
        Ok(Self(zeroize::Zeroizing::new(bytes.to_vec())))
    }
    fn bytes(&self) -> &[u8] {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_round_trip() {
        let protected = Protected::new(b"-----BEGIN OPENSSH PRIVATE KEY-----").unwrap();
        protected.with(|b| assert_eq!(b, b"-----BEGIN OPENSSH PRIVATE KEY-----"));
        let empty = Protected::new(b"").unwrap();
        empty.with(|b| assert!(b.is_empty()));
    }

    /// The kernel lists the mapping with the `dd` ("do not dump") flag.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_pages_are_left_out_of_core_dumps() {
        let protected = Protected::new(&[7; 5000]).unwrap();
        let start = format!("{:x}-", protected.inner.address());
        let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap();
        let region = smaps
            .split_inclusive('\n')
            .skip_while(|line| !line.starts_with(&start))
            .take_while(|line| !line.starts_with("VmFlags:"))
            .count();
        assert!(region > 0, "mapping not found");
        let flags = smaps
            .split_inclusive('\n')
            .skip_while(|line| !line.starts_with(&start))
            .find(|line| line.starts_with("VmFlags:"))
            .unwrap();
        assert!(flags.split_whitespace().any(|f| f == "dd"), "{flags}");
        protected.with(|b| assert_eq!(b.len(), 5000));
    }
}
