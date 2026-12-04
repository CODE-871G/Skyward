//! Start processors before init starts the health and recovery services.

use anyhow::{ensure, Context, Result};
use skyward_config::{Firmware, FirmwarePartition};
use skyward_install::image;
use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::ptr;
use std::thread;

/// The first folder the firmware loader looks in that a recovery can
/// write.
const FIRMWARE: &str = "/etc/firmware";

/// Mount point visible only to the thread reading a partition's firmware.
const PARTITION: &str = "/skyward/run/firmware-read";

pub fn start(config: &FirmwarePartition) -> Result<()> {
    let shown = Path::new("/firmware");
    if !skyward_block::mount::is_mount_point(shown)? {
        // The installed vendor is not mounted yet. Use the same table the
        // stock recovery uses to mount firmware during its fs action.
        let table = fs::read_to_string("/vendor/etc/charger_fstab.qti")?;
        let entry = skyward_block::fstab::entries(&table).into_iter()
            .find(|entry| Path::new(&entry.device).file_name().is_some_and(|n| n == config.partition.as_str()))
            .context("the recovery's charger table does not mount the firmware partition")?;
        let at = Path::new(&entry.mount_point);
        fs::create_dir_all(at)?;
        if !skyward_block::mount::is_mount_point(at)? {
            ensure!(entry.options.iter().any(|o| o == "ro"), "firmware must be mounted read-only");
            skyward_block::mount::mount(Path::new(&skyward_block::fstab::device(&entry)?), at, &entry.filesystem, &entry.options)?;
        }
        fs::create_dir_all(shown)?;
        skyward_block::mount::bind(at, shown)?;
    }
    // A later vendor mount must not hide firmware while remoteproc is
    // requesting another segment of its image.
    fs::write("/sys/module/firmware_class/parameters/path", "/firmware/image")?;
    if let Some(name) = &config.remoteproc {
        let mut found = false;
        for entry in fs::read_dir("/sys/class/remoteproc")? {
            let at = entry?.path();
            let kernel_name = fs::read_to_string(at.join("name"))?;
            if kernel_name.trim() != name && !kernel_name.trim().ends_with(&format!(".remoteproc-{name}")) {
                continue;
            }
            found = true;
            let state = fs::read_to_string(at.join("state"))?;
            match state.trim() {
                "offline" => fs::write(at.join("state"), "start")?,
                "running" => {},
                state => anyhow::bail!("{name} is {state}; refusing to repeat a partial processor boot"),
            }
            skyward_sys::kmsg(&format!("{name}: {}", fs::read_to_string(at.join("state"))?.trim()))?;
            break;
        }
        ensure!(found, "no remote processor named {name}");
    }
    Ok(())
}

/// Put a file the driver asks for where the firmware loader looks. One the
/// phone may be without is passed over where the phone has none, and the
/// loader then tells the driver so, as it does in the phone's own system.
pub fn place(file: &Firmware) -> Result<()> {
    let to = Path::new(FIRMWARE).join(&file.name);
    let dir = to.parent().expect("a firmware file is in a folder");
    fs::create_dir_all(dir).with_context(|| format!("make {}", dir.display()))?;
    let bytes = match &file.partition {
        None => read(Path::new(&file.path), file.optional).with_context(|| format!("read {}", file.path))?,
        Some(partition) => {
            let dev = Path::new(skyward_block::BY_NAME).join(partition);
            read_partition(&dev, Path::new(&file.path), file.optional)
                .with_context(|| format!("read {} on {partition}", file.path))?
        }
    };
    match bytes {
        Some(bytes) => fs::write(&to, bytes).with_context(|| format!("write {}", to.display())),
        None => skyward_sys::kmsg(&format!("the phone has no {}, and the driver starts without it", file.path)),
    }
}

fn read(path: &Path, optional: bool) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if optional && e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn read_partition(device: &Path, path: &Path, optional: bool) -> Result<Option<Vec<u8>>> {
    let mut head = [0; image::HEAD];
    fs::File::open(device)?.read_exact(&mut head)?;
    let ty = image::filesystem(&head).context("unknown firmware partition filesystem")?;
    let mut options = vec!["ro".into()];
    if ty == image::Filesystem::Ext4 {
        options.push("noload".into());
    }
    let at = Path::new(PARTITION);
    fs::create_dir_all(at)?;
    // The mount dies with this reader, including on a read error. Keeping it
    // private also lets us read a device held read-only in another namespace.
    thread::scope(|scope| {
        thread::Builder::new().spawn_scoped(scope, || {
            if unsafe { libc::unshare(libc::CLONE_NEWNS) } != 0 {
                return Err(io::Error::last_os_error()).context("unshare firmware mount namespace");
            }
            if unsafe { libc::mount(ptr::null(), c"/".as_ptr(), ptr::null(), libc::MS_REC | libc::MS_PRIVATE, ptr::null()) } != 0 {
                return Err(io::Error::last_os_error()).context("make firmware mounts private");
            }
            skyward_block::mount::mount(device, at, ty.name(), &options)?;
            Ok(read(&at.join(path), optional)?)
        })?.join().expect("the firmware reader does not panic")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a mounted, read-only ext4 loop fixture with calibration.bin held open"]
    fn reads_a_held_partition_without_changing_its_mounts() -> Result<()> {
        let loop_device = std::env::var_os("SKYWARD_TEST_FIRMWARE_DEVICE").context("supply the ext4 loop fixture")?;
        let device = Path::new(&loop_device);
        let number = skyward_block::devnum(device)?;
        ensure!(number.0 == 7, "the fixture must be a loop device");
        let before = skyward_block::mount::points_of(number)?;
        ensure!(!before.is_empty(), "mount the loop fixture before starting the test");
        for _ in 0..2 {
            assert_eq!(read_partition(device, Path::new("calibration.bin"), false)?.as_deref(), Some(b"skyward-wlan-test".as_slice()));
        }
        assert_eq!(read_partition(device, Path::new("missing"), true)?, None);
        let err = read_partition(device, Path::new("missing"), false).unwrap_err();
        assert_eq!(err.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::NotFound);
        assert_eq!(skyward_block::mount::points_of(number)?, before);
        Ok(())
    }
}
