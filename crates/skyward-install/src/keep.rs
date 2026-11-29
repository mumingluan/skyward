//! Keeping this recovery in the recovery (or `vendor_boot`) partitions an
//! install writes over: this recovery as its partition holds it, what each
//! slot's partition held before the install, and which slots get it back
//! after.

use crate::image;
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use skyward_vab::Slot;
use std::fs::File;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// What a slot's recovery partition holds: a digest of all of it, and
/// whether that is Skyward, any build of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Held {
    pub digest: [u8; 32],
    pub skyward: bool,
}

/// This recovery, held from the current slot's recovery partition before
/// an install, and what each slot's partition held then, slot A first.
pub struct Kept {
    dir: PathBuf,
    partition: &'static str,
    image: Vec<u8>,
    own: [u8; 32],
    before: [Held; 2],
    /// Digests produced when overlaying Skyward onto each slot's `vendor_boot`.
    written: Mutex<[Option<[u8; 32]>; 2]>,
}

impl Kept {
    /// Hold this recovery from the recovery partitions among the links in
    /// `dir`, before an install; none when the partition of the `current`
    /// slot does not hold Skyward, as when it was started without being
    /// flashed.
    pub fn hold(dir: &Path, current: Slot) -> Result<Option<Kept>> {
        let partition = image::recovery_partition(dir);
        let (a, image_a) = read(&image::device(dir, partition, Slot::A))?;
        let (b, image_b) = read(&image::device(dir, partition, Slot::B))?;
        let (held, image) = match current {
            Slot::A => (a, image_a),
            Slot::B => (b, image_b),
        };
        Ok(held.skyward.then(|| Kept {
            dir: dir.to_path_buf(),
            partition,
            image,
            own: held.digest,
            before: [a, b],
            written: Mutex::new([None, None]),
        }))
    }

    /// The slots whose recovery partition gets this recovery back, by what
    /// the partitions hold once the install is done; `next` is the slot
    /// that starts next.
    pub fn wanted(&self, next: Slot) -> Result<Vec<Slot>> {
        let (mut a, _) = read(&image::device(&self.dir, self.partition, Slot::A))?;
        let (mut b, _) = read(&image::device(&self.dir, self.partition, Slot::B))?;
        let written = *self.written.lock().expect("written digests lock");
        if written[0] == Some(a.digest) {
            a.digest = self.own;
        }
        if written[1] == Some(b.digest) {
            b.digest = self.own;
        }
        Ok(restore(self.before, [a, b], self.own, next))
    }

    /// Write this recovery into the recovery partitions of `slots` and read
    /// each back; `progress` hears the bytes so far, of all.
    pub fn write(&self, slots: &[Slot], progress: &mut dyn FnMut(u64, u64)) -> Result<()> {
        if self.partition == "recovery" {
            let devices: Vec<PathBuf> = slots.iter().map(|&slot| image::device(&self.dir, self.partition, slot)).collect();
            return image::flash(&mut Cursor::new(&self.image), self.image.len() as u64, &devices, progress);
        }
        let mut patched_per_slot = Vec::with_capacity(slots.len());
        let mut grand_total = 0u64;
        for &slot in slots {
            let path = image::device(&self.dir, self.partition, slot);
            let (_, target_bytes) = read(&path)?;
            let patched = image::overlay_skyward_vendor_boot(&self.image, &target_bytes)?;
            grand_total += patched.len() as u64 * 2;
            patched_per_slot.push((slot, path, patched));
        }
        let mut completed = 0u64;
        for (slot, path, patched) in patched_per_slot {
            let digest: [u8; 32] = Sha256::digest(&patched).into();
            let len = patched.len() as u64;
            let base = completed;
            image::flash(&mut Cursor::new(&patched), len, &[path], &mut |done, _| {
                progress(base + done, grand_total);
            })?;
            completed += len * 2;
            self.written.lock().expect("written digests lock")[slot.number() as usize] = Some(digest);
        }
        Ok(())
    }
}

/// What the partition at `path` holds, read past any pages cached of it,
/// and all of it.
fn read(path: &Path) -> Result<(Held, Vec<u8>)> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    image::drop_cache(&file).with_context(|| format!("drop the cached pages of {}", path.display()))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).with_context(|| format!("read {}", path.display()))?;
    let skyward = image::is_skyward(&mut Cursor::new(&bytes)).with_context(|| format!("look into {}", path.display()))?;
    Ok((Held { digest: Sha256::digest(&bytes).into(), skyward }, bytes))
}

/// The slots whose recovery partition gets this recovery back once an
/// install is done, by what each held `before` and `after` it, slot A
/// first: the slot that starts next, `next`, unless it holds this build,
/// whose digest is `own`; and any other the install wrote over with
/// something that is not Skyward.
pub fn restore(before: [Held; 2], after: [Held; 2], own: [u8; 32], next: Slot) -> Vec<Slot> {
    [Slot::A, Slot::B]
        .into_iter()
        .filter(|&slot| {
            let k = slot.number() as usize;
            match slot == next {
                true => after[k].digest != own,
                false => after[k].digest != before[k].digest && !after[k].skyward,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::samples::{lz4_legacy, recovery};
    use skyward_bootimg::{Ramdisk, VendorBootImage};

    const SKYWARD: Held = Held { digest: [1; 32], skyward: true };
    const OWN: [u8; 32] = SKYWARD.digest;
    /// Another build of Skyward.
    const OTHER_BUILD: Held = Held { digest: [4; 32], skyward: true };
    const STOCK: Held = Held { digest: [2; 32], skyward: false };
    const OLD: Held = Held { digest: [3; 32], skyward: false };

    #[test]
    fn the_slot_that_starts_next_gets_this_build() {
        assert_eq!(restore([SKYWARD, OLD], [SKYWARD, STOCK], OWN, Slot::B), [Slot::B], "an update or a package that went to slot B");
        assert_eq!(restore([SKYWARD, OLD], [SKYWARD, OLD], OWN, Slot::B), [Slot::B], "an older recovery there, left alone by the install");
        assert_eq!(restore([SKYWARD, OTHER_BUILD], [SKYWARD, OTHER_BUILD], OWN, Slot::B), [Slot::B], "another build of Skyward there");
        assert!(restore([SKYWARD, SKYWARD], [SKYWARD, SKYWARD], OWN, Slot::A).is_empty(), "this recovery is there already");
    }

    #[test]
    fn elsewhere_it_goes_back_only_where_the_install_wrote_something_else() {
        assert!(restore([SKYWARD, OLD], [SKYWARD, OLD], OWN, Slot::A).is_empty(), "a package that left recovery alone, such as a root installer");
        assert_eq!(restore([SKYWARD, OLD], [SKYWARD, STOCK], OWN, Slot::A), [Slot::B]);
        assert_eq!(restore([SKYWARD, OLD], [STOCK, STOCK], OWN, Slot::A), [Slot::A, Slot::B]);
        assert!(restore([SKYWARD, OLD], [SKYWARD, OTHER_BUILD], OWN, Slot::A).is_empty(), "a package that put another build of Skyward in");
    }

    /// Recovery partitions of `size` bytes holding `a` and `b`.
    fn partitions(a: &[u8], b: &[u8], size: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, image) in [("recovery_a", a), ("recovery_b", b)] {
            let mut bytes = image.to_vec();
            bytes.resize(size, 0);
            std::fs::write(dir.path().join(name), bytes).unwrap();
        }
        dir
    }

    #[test]
    fn this_recovery_goes_back_where_an_install_wrote_over_it() {
        let (skyward, stock) = (recovery(true), recovery(false));
        let size = skyward.len().max(stock.len()) + 4096;
        let dir = partitions(&skyward, &stock, size);
        let kept = Kept::hold(dir.path(), Slot::A).unwrap().expect("slot A's partition holds Skyward");
        assert!(kept.wanted(Slot::A).unwrap().is_empty(), "nothing written over");
        // A package puts the stock recovery in both slots.
        let mut written = stock.clone();
        written.resize(size, 0);
        std::fs::write(dir.path().join("recovery_a"), &written).unwrap();
        assert_eq!(kept.wanted(Slot::A).unwrap(), [Slot::A], "slot B held the stock recovery already");
        let mut told = Vec::new();
        kept.write(&[Slot::A], &mut |done, total| told.push((done, total))).unwrap();
        assert_eq!(told.last(), Some(&(2 * size as u64, 2 * size as u64)), "written and read back");
        let mut whole = skyward.clone();
        whole.resize(size, 0);
        assert_eq!(std::fs::read(dir.path().join("recovery_a")).unwrap(), whole);
        assert!(kept.wanted(Slot::A).unwrap().is_empty());
        assert_eq!(kept.wanted(Slot::B).unwrap(), [Slot::B], "an install that has slot B start next");
    }

    #[test]
    fn vendor_boot_recovery_overlays_skyward_onto_new_ota_modules_and_dtb() {
        let make_vb = |skyward: bool, ko_data: &[u8], dtb: &[u8], part_size: usize| -> Vec<u8> {
            let mut rd = Ramdisk { entries: Vec::new() };
            rd.add("lib/modules/mtk_drm.ko", 0o644, ko_data.to_vec()).unwrap();
            rd.add("system/bin/recovery", 0o755, if skyward { b"skyward-bin".to_vec() } else { b"stock-bin".to_vec() }).unwrap();
            rd.add("prop.default", 0o644, b"ro.product.device=OP5607L1\nro.build.version.release=17\n".to_vec()).unwrap();
            if skyward {
                // Older PHT110 recoveries requested a DMA32 change at pack time.
                // Keeping recovery across an OTA must preserve the target DTB.
                let config = include_str!("../../../devices/pht110.toml").replace("[wlan]", "[wlan]\ndma32 = true");
                rd.add("skyward/device.toml", 0o644, config.into_bytes()).unwrap();
            }
            let compressed = lz4_legacy(&rd.archive().unwrap());
            let vb = VendorBootImage {
                header_version: 4,
                page_size: 4096,
                kernel_addr: 0x4000_0000,
                ramdisk_addr: 0x66f0_0000,
                cmdline: [0; 2048],
                tags_addr: 0,
                name: [0; 16],
                dtb_addr: 0x47c8_0000,
                dtb: dtb.to_vec(),
                ramdisk: compressed,
                table: Vec::new(),
                primary_index: None,
                bootconfig: Vec::new(),
            };
            let raw = vb.to_bytes().unwrap();
            skyward_bootimg::avb::footed(&raw, "vendor_boot", part_size, &[0x11; 32]).unwrap()
        };

        let size = 1 << 20;
        let slot_a = make_vb(true, b"old-5.15.197-ko", b"old-dtb", size);
        let slot_b_new_ota = make_vb(false, b"new-5.15.205-ko", b"new-ota-dtb", size);

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("vendor_boot_a"), &slot_a).unwrap();
        std::fs::write(dir.path().join("vendor_boot_b"), &slot_b_new_ota).unwrap();

        let kept = Kept::hold(dir.path(), Slot::A).unwrap().expect("vendor_boot_a holds Skyward");
        assert_eq!(kept.wanted(Slot::B).unwrap(), [Slot::B]);
        kept.write(&[Slot::B], &mut |_, _| {}).unwrap();
        assert!(kept.wanted(Slot::B).unwrap().is_empty(), "slot B now holds this Skyward build");

        let out_b = std::fs::read(dir.path().join("vendor_boot_b")).unwrap();
        assert_eq!(&out_b[size - 64..size - 60], b"AVBf");
        assert!(image::is_skyward(&mut Cursor::new(&out_b)).unwrap());
        let parsed_b = VendorBootImage::parse(&out_b).unwrap();
        assert_eq!(parsed_b.dtb, b"new-ota-dtb", "new OTA DTB preserved");
        let rd_b = Ramdisk::decode(&parsed_b.ramdisk).unwrap();
        assert_eq!(rd_b.find("lib/modules/mtk_drm.ko").unwrap().data, b"new-5.15.205-ko", "new OTA kernel module preserved");
        assert_eq!(rd_b.find("system/bin/recovery").unwrap().data, b"skyward-bin", "Skyward binary overlaid");
    }

    #[test]
    fn nothing_is_kept_when_this_recovery_was_started_without_being_flashed() {
        let dir = partitions(&recovery(false), &recovery(false), 1 << 20);
        assert!(Kept::hold(dir.path(), Slot::B).unwrap().is_none());
        let erased = partitions(&recovery(true), &[], 1 << 20);
        assert!(Kept::hold(erased.path(), Slot::B).unwrap().is_none(), "an erased partition");
        assert!(Kept::hold(erased.path(), Slot::A).unwrap().is_some());
    }
}
