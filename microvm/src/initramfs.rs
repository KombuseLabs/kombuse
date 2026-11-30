//! The initramfs a backend boots: the init as `/init`, and any other files,
//! in the `newc` format the kernel unpacks. The same entries give the same
//! bytes, so its SHA-256 pins it.
//!
//! The kernel's own built-in initramfs, unpacked first, is expected to
//! bring `/dev/console`, so the init's lines reach the serial console.

/// One file of a `newc` archive.
#[derive(Clone, Copy, Debug)]
pub struct Entry<'a> {
    /// Its path in the archive, without a leading `/`.
    pub name: &'a str,
    /// Its mode, file type included (`0o100755` for a program).
    pub mode: u32,
    /// Its bytes.
    pub data: &'a [u8],
}

/// `entries` as a `newc` archive, the format the kernel takes as an
/// initramfs: owned by root, dated 1970, so that the same entries give the
/// same bytes.
pub fn newc(entries: &[Entry<'_>]) -> Vec<u8> {
    let mut archive = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let inode = u32::try_from(index + 1).unwrap_or(u32::MAX);
        header(&mut archive, inode, entry.mode, entry.name, entry.data);
    }
    header(&mut archive, 0, 0, "TRAILER!!!", &[]);
    archive
}

fn header(archive: &mut Vec<u8>, inode: u32, mode: u32, name: &str, data: &[u8]) {
    let size = u32::try_from(data.len()).unwrap_or(u32::MAX);
    let name_size = u32::try_from(name.len() + 1).unwrap_or(u32::MAX);
    // ino, mode, uid, gid, nlink, mtime, filesize, devmajor, devminor,
    // rdevmajor, rdevminor, namesize, check
    let fields = [inode, mode, 0, 0, 1, 0, size, 0, 0, 0, 0, name_size, 0];
    archive.extend_from_slice(b"070701");
    for field in fields {
        archive.extend_from_slice(format!("{field:08X}").as_bytes());
    }
    archive.extend_from_slice(name.as_bytes());
    archive.push(0);
    pad(archive);
    archive.extend_from_slice(data);
    pad(archive);
}

/// Pads to a multiple of four bytes, as `newc` aligns names and data.
fn pad(archive: &mut Vec<u8>) {
    while !archive.len().is_multiple_of(4) {
        archive.push(0);
    }
}

#[cfg(test)]
mod tests {
    use super::{Entry, newc};

    #[test]
    fn newc_headers_name_sizes_and_alignment() {
        let archive = newc(&[Entry {
            name: "init",
            mode: 0o100_755,
            data: b"abcde",
        }]);
        let text = String::from_utf8_lossy(&archive[..110]);
        assert!(text.starts_with("070701"));
        // mode, filesize and namesize, as 8 hex digits each
        assert_eq!(&text[14..22], "000081ED");
        assert_eq!(&text[54..62], "00000005");
        assert_eq!(&text[94..102], "00000005");
        // header 110 + "init\0" 5 = 115, padded to 116; then 5 bytes of
        // data padded to 8
        assert_eq!(&archive[110..115], b"init\0");
        assert_eq!(&archive[116..121], b"abcde");
        assert_eq!(&archive[124..130], b"070701");
        assert!(archive.windows(10).any(|window| window == b"TRAILER!!!"));
        assert!(archive.len().is_multiple_of(4));
    }
}
