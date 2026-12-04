//! Making a block device out of part of a file, which is how the bundles a
//! phone keeps its shared libraries in are opened.

#[cfg(target_os = "android")]
pub use android::*;

#[cfg(target_os = "android")]
mod android {
    use anyhow::{ensure, Context, Result};
    use std::fs::File;
    use std::io::{Read, Seek, SeekFrom};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};

    const CONTROL: &str = "/dev/loop-control";

    const GET_FREE: u32 = 0x4C82;
    const CONFIGURE: u32 = 0x4C0A;

    /// The device only ever reads. It stays pointed at the file until the
    /// recovery ends, which is as long as anything mounted from it lasts.
    const READ_ONLY: u32 = 1;

    /// Every field is a plain number or a run of bytes, so the request is
    /// made by zeroing it and filling in what matters.
    #[repr(C)]
    struct Info {
        device: u64,
        inode: u64,
        rdevice: u64,
        offset: u64,
        size_limit: u64,
        number: u32,
        encrypt_type: u32,
        encrypt_key_size: u32,
        flags: u32,
        file_name: [u8; 64],
        crypt_name: [u8; 64],
        encrypt_key: [u8; 32],
        init: [u64; 2],
    }

    #[repr(C)]
    struct Config {
        fd: u32,
        block_size: u32,
        info: Info,
        reserved: [u64; 8],
    }

    /// Open `file` from `offset` for `length` bytes as a block device, and
    /// give its path. The device goes away once whatever is mounted from it
    /// is unmounted.
    pub fn attach(file: &Path, offset: u64, length: u64) -> Result<PathBuf> {
        let backing = File::open(file).with_context(|| format!("open {}", file.display()))?;
        let control = File::open(CONTROL).with_context(|| format!("open {CONTROL}"))?;
        let number = unsafe { libc::ioctl(control.as_raw_fd(), GET_FREE as libc::Ioctl) };
        if number < 0 {
            return Err(std::io::Error::last_os_error()).context("ask for a free loop device");
        }
        let path = free_device(number as u32)?;
        let device = File::options()
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        let mut config: Config = unsafe { std::mem::zeroed() };
        config.fd = backing.as_raw_fd() as u32;
        config.info.offset = offset;
        config.info.size_limit = length;
        config.info.flags = READ_ONLY;
        if unsafe { libc::ioctl(device.as_raw_fd(), CONFIGURE as libc::Ioctl, &mut config) } < 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| format!("point {} at {}", path.display(), file.display()));
        }
        Ok(path)
    }

    /// Move a read-only loop to a sealed RAM copy before replacing the
    /// partition beneath it. The active mount and its open files keep the
    /// same device, offsets and contents. Only the loop's range is copied.
    pub fn preserve(device: &Path, backing: &Path) -> Result<()> {
        let dev = File::open(device)?;
        let mut info: Info = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(dev.as_raw_fd(), 0x4c05, &mut info) } < 0 { // LOOP_GET_STATUS64
            return Err(std::io::Error::last_os_error()).context("read loop backing identity");
        }
        let mut source = File::open(backing)?;
        let md = source.metadata()?;
        ensure!(info.flags & READ_ONLY != 0 && (info.device, info.inode) == (md.dev(), md.ino()),
                "{} no longer holds the read-only {}", device.display(), backing.display());
        let available = md.len().checked_sub(info.offset).context("loop offset outside its file")?;
        let size = if info.size_limit == 0 { available } else { info.size_limit.min(available) };
        let fd = unsafe { libc::syscall(libc::SYS_memfd_create, c"skyward-apex".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
        if fd < 0 { return Err(std::io::Error::last_os_error()).context("allocate RAM backing for loop"); }
        let mut copy = unsafe { File::from_raw_fd(fd as i32) };
        copy.set_len(md.len())?;
        source.seek(SeekFrom::Start(info.offset))?;
        copy.seek(SeekFrom::Start(info.offset))?;
        ensure!(std::io::copy(&mut source.take(size), &mut copy)? == size, "short read of {}", backing.display());
        let seals = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
        if unsafe { libc::fcntl(copy.as_raw_fd(), libc::F_ADD_SEALS, seals) } < 0 {
            return Err(std::io::Error::last_os_error()).context("seal loop backing");
        }
        if unsafe { libc::ioctl(dev.as_raw_fd(), 0x4c06, copy.as_raw_fd()) } < 0 { // LOOP_CHANGE_FD
            return Err(std::io::Error::last_os_error()).with_context(|| format!("move {} to RAM", device.display()));
        }
        Ok(())
    }

    /// Where the kernel put the loop device it just handed out: Android
    /// keeps its block devices in their own directory.
    fn free_device(number: u32) -> Result<PathBuf> {
        for dir in ["/dev/block", "/dev"] {
            let path = Path::new(dir).join(format!("loop{number}"));
            if path.exists() {
                return Ok(path);
            }
        }
        anyhow::bail!("the kernel handed out loop device {number}, which is in neither /dev/block nor /dev")
    }
}
