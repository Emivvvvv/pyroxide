use shared_memory::{Shmem, ShmemConf};

const LENGTH_PREFIX_BYTES: usize = 8;

/// Builds a unique segment name. macOS rejects names longer than 31 bytes.
pub(crate) fn request_name() -> String {
    format!(
        "pyrox_req_{}_{:08x}",
        std::process::id(),
        rand::random::<u32>()
    )
}

pub(crate) fn response_name_prefix(pid: u32) -> String {
    format!("pyrox_res_{pid}_")
}

pub(crate) fn response_name() -> String {
    format!(
        "{}{:08x}",
        response_name_prefix(std::process::id()),
        rand::random::<u32>()
    )
}

/// Encodes the frame body that points at a segment: exact data length, then name.
///
/// The length is explicit because macOS and Windows round a mapping up to whole
/// pages, so the size seen by the opener is not the size of the data.
pub(crate) fn encode_reference(len: usize, name: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(LENGTH_PREFIX_BYTES + name.len());
    bytes.extend_from_slice(&(len as u64).to_be_bytes());
    bytes.extend_from_slice(name.as_bytes());
    bytes
}

pub(crate) fn decode_reference(bytes: &[u8]) -> Result<(usize, &str), String> {
    let (len, name) = bytes
        .split_first_chunk::<LENGTH_PREFIX_BYTES>()
        .ok_or_else(|| "Truncated shared-memory reference".to_string())?;
    let len = crate::config::checked_ipc_len(
        u64::from_be_bytes(*len),
        crate::config::get_max_ipc_frame_bytes(),
        "shared-memory frame",
    )?;
    let name = std::str::from_utf8(name).map_err(|e| format!("Invalid SHM name: {e}"))?;
    Ok((len, name))
}

pub(crate) struct ShmemGuard {
    shm: Option<Shmem>,
}

impl ShmemGuard {
    pub(crate) fn create(size: usize, os_id: &str) -> Result<Self, String> {
        let shm = ShmemConf::new()
            .size(size)
            .os_id(os_id)
            .create()
            .map_err(|e| format!("Failed to create shared memory: {e}"))?;
        Ok(Self { shm: Some(shm) })
    }

    pub(crate) fn open(os_id: &str) -> Result<Self, String> {
        let mut last_err = None;
        for _ in 0..10 {
            match ShmemConf::new().os_id(os_id).open() {
                Ok(shm) => {
                    #[cfg(unix)]
                    unlink_name(os_id);
                    return Ok(Self { shm: Some(shm) });
                }
                Err(e) => {
                    last_err = Some(e);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        }
        let e = last_err.unwrap();
        Err(format!(
            "Failed to open shared memory segment '{os_id}': {e}"
        ))
    }

    pub(crate) fn len(&self) -> usize {
        self.shm.as_ref().map_or(0, Shmem::len)
    }

    /// Returns the first `len` bytes, or an error if the mapping is smaller.
    pub(crate) fn data(&self, len: usize) -> Result<&[u8], String> {
        self.as_slice().get(..len).ok_or_else(|| {
            format!(
                "Shared memory size {} is smaller than its declared length {len}",
                self.len()
            )
        })
    }

    fn as_slice(&self) -> &[u8] {
        if let Some(ref shm) = self.shm {
            // SAFETY: `shm` owns a mapping valid for exactly `shm.len()` bytes.
            unsafe { std::slice::from_raw_parts(shm.as_ptr(), shm.len()) }
        } else {
            &[]
        }
    }

    pub(crate) fn as_ptr(&self) -> *mut u8 {
        if let Some(ref shm) = self.shm {
            shm.as_ptr()
        } else {
            std::ptr::null_mut()
        }
    }

    pub(crate) fn copy_from_slice(&self, data: &[u8]) -> Result<(), String> {
        if self.len() < data.len() {
            return Err(format!(
                "Shared memory size {} is smaller than payload size {}",
                self.len(),
                data.len()
            ));
        }
        // SAFETY: the shared-memory mapping is valid for `self.len()` bytes,
        // which is at least `data.len()`, and the slices do not overlap.
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), self.as_ptr(), data.len());
        }
        Ok(())
    }
}

impl Drop for ShmemGuard {
    fn drop(&mut self) {
        if let Some(_shm) = self.shm.take() {
            #[cfg(unix)]
            unlink_name(_shm.get_os_id());
        }
    }
}

#[cfg(unix)]
fn unlink_name(os_id: &str) {
    if let Ok(c_name) = std::ffi::CString::new(os_id) {
        // SAFETY: `c_name` is a valid null-terminated name for `shm_unlink`.
        unsafe {
            libc::shm_unlink(c_name.as_ptr());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_excludes_page_rounding() {
        let name = request_name();
        // Stand-in for a platform that rounds the mapping up to a full page.
        let created = ShmemGuard::create(4096, &name).unwrap();
        created.copy_from_slice(b"exact").unwrap();
        let reference = encode_reference(5, &name);

        let (len, decoded_name) = decode_reference(&reference).unwrap();
        let opened = ShmemGuard::open(decoded_name).unwrap();
        assert_eq!(opened.data(len).unwrap(), b"exact");
        assert!(opened.data(1 << 20).is_err());
    }

    #[test]
    fn truncated_reference_is_rejected() {
        assert!(decode_reference(b"short").is_err());
    }

    #[test]
    fn names_fit_the_macos_limit() {
        // The largest Linux PID has seven digits.
        let longest = format!("{}{:08x}", response_name_prefix(4_194_304), u32::MAX);
        assert!(longest.len() < 31, "{longest}");
        assert!(request_name().len() < 31);
    }
}
