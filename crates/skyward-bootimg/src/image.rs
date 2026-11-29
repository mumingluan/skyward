use abootimg_oxide::{binrw::io::Cursor, Header, HeaderV3};
use anyhow::{anyhow, bail, ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;

const PAGE: usize = 4096;

// PHT110 17.0.0.100 has a single platform ramdisk. Its LK maps this,
// init_boot's compressed ramdisk and a 2 KiB bootconfig area into 64 MiB.
const PHT110_VENDOR_RAMDISK_MAX: usize = (64 << 20) - 3_588_102 - 2048;
const PHT110_DTB_SHA256: [u8; 32] = [
    0x84, 0x0d, 0x05, 0xca, 0x5b, 0xee, 0x8e, 0xf4, 0x28, 0x3b, 0x71, 0x4e, 0xe5, 0xf3, 0xaf, 0xf2,
    0x22, 0x53, 0xbb, 0x64, 0x05, 0xce, 0xbf, 0x89, 0xb6, 0xa7, 0x5f, 0x75, 0xc9, 0x3d, 0x5b, 0x3e,
];

pub const BOOT_MAGIC: &[u8; 8] = b"ANDROID!";
pub const VENDOR_BOOT_MAGIC: &[u8; 8] = b"VNDRBOOT";

const VENDOR_HEADER_V3_LEN: usize = 2112;
const VENDOR_HEADER_V4_LEN: usize = 2128;
const VENDOR_RAMDISK_TABLE_ENTRY_V4_LEN: usize = 108;
const VENDOR_RAMDISK_TYPE_RECOVERY: u32 = 2;

/// A boot image with header version 3 or 4 (`boot`, `init_boot`, `recovery`)
/// split into its header, kernel and ramdisk.
pub struct BootImage {
    pub header: HeaderV3,
    pub kernel: Vec<u8>,
    pub ramdisk: Vec<u8>,
}

/// One entry of a `vendor_boot` version 4 ramdisk table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VendorRamdiskEntry {
    pub ramdisk_type: u32,
    pub ramdisk_name: [u8; 32],
    pub board_id: [u8; 64],
    /// Any trailing bytes past the standard 108-byte v4 table entry.
    pub extra: Vec<u8>,
    pub data: Vec<u8>,
}

/// A `vendor_boot` image with header version 3 or 4 (`VNDRBOOT`), which
/// holds the recovery ramdisk on phones without a dedicated `recovery`
/// partition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VendorBootImage {
    pub header_version: u32,
    pub page_size: u32,
    pub kernel_addr: u32,
    pub ramdisk_addr: u32,
    pub cmdline: [u8; 2048],
    pub tags_addr: u32,
    pub name: [u8; 16],
    pub dtb_addr: u64,
    pub dtb: Vec<u8>,
    /// The recovery (or unified platform+recovery) ramdisk slice.
    pub ramdisk: Vec<u8>,
    /// Version 4 ramdisk table entries; `primary_index` marks the entry
    /// whose contents `ramdisk` replaces when written back.
    pub table: Vec<VendorRamdiskEntry>,
    pub primary_index: Option<usize>,
    pub bootconfig: Vec<u8>,
}

/// An image that holds a phone's recovery ramdisk: either a `recovery`
/// `BootImage` (`ANDROID!` v3/v4) or a `VendorBootImage` (`VNDRBOOT`).
pub enum RecoveryImage {
    Boot(BootImage),
    VendorBoot(Box<VendorBootImage>),
}

fn section(bytes: &[u8], at: usize, len: u32, what: &str) -> Result<Vec<u8>> {
    let end = at.checked_add(len as usize).ok_or_else(|| anyhow!("{what} size overflows"))?;
    bytes.get(at..end).map(<[u8]>::to_vec).ok_or_else(|| anyhow!("{what} runs past the end of the image"))
}

fn u32_le(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4-byte slice"))
}

fn u64_le(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8-byte slice"))
}

fn align_up(len: usize, page: usize) -> Result<usize> {
    ensure!(page > 0 && page.is_power_of_two(), "invalid page size {page}");
    len.checked_add(page - 1).map(|v| v / page * page).ok_or_else(|| anyhow!("image offset overflows"))
}

fn pad_to(out: &mut Vec<u8>, page: usize) {
    out.resize(out.len().div_ceil(page) * page, 0);
}

impl BootImage {
    pub fn read(path: &Path) -> Result<Self> {
        let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
        BootImage::parse(&bytes).with_context(|| format!("read {}", path.display()))
    }

    /// The image `bytes` hold, as a partition holds it: the image, then
    /// whatever fills the partition after it.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let header = match Header::parse(&mut Cursor::new(bytes)).context("header")? {
            Header::V3(h) => h,
            Header::V0(h) => bail!("header version {} predates the ramdisk-only layout", h.header_version()),
        };
        let kernel = section(bytes, HeaderV3::kernel_position(), header.kernel_size, "kernel")?;
        let ramdisk = section(bytes, header.ramdisk_position(), header.ramdisk_size, "ramdisk")?;
        Ok(BootImage { header, kernel, ramdisk })
    }

    /// The image with sizes taken from its parts. A version 4 header keeps its
    /// version but carries no boot signature; unlocked bootloaders do not ask
    /// for one.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut header = self.header.clone();
        header.kernel_size = u32::try_from(self.kernel.len()).context("kernel size")?;
        header.ramdisk_size = u32::try_from(self.ramdisk.len()).context("ramdisk size")?;
        header.v4_signature_size = header.v4_signature_size.map(|_| 0);
        let mut out = Vec::new();
        Header::V3(header).write(&mut out).context("write header")?;
        pad_to(&mut out, PAGE);
        out.extend_from_slice(&self.kernel);
        pad_to(&mut out, PAGE);
        out.extend_from_slice(&self.ramdisk);
        pad_to(&mut out, PAGE);
        Ok(out)
    }
}

impl VendorBootImage {
    pub fn read(path: &Path) -> Result<Self> {
        let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
        VendorBootImage::parse(&bytes).with_context(|| format!("read {}", path.display()))
    }

    /// Parse a `VNDRBOOT` v3 or v4 image from `bytes`.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() >= VENDOR_HEADER_V3_LEN, "vendor_boot image shorter than header");
        ensure!(&bytes[..8] == VENDOR_BOOT_MAGIC, "not a VNDRBOOT image");
        let header_version = u32_le(bytes, 8);
        ensure!(header_version == 3 || header_version == 4, "unsupported vendor_boot header version {header_version}");
        if header_version == 4 {
            ensure!(bytes.len() >= VENDOR_HEADER_V4_LEN, "vendor_boot v4 image shorter than v4 header");
        }
        let page_size = u32_le(bytes, 12);
        let page = page_size as usize;
        let kernel_addr = u32_le(bytes, 16);
        let ramdisk_addr = u32_le(bytes, 20);
        let vendor_ramdisk_size = u32_le(bytes, 24);
        let mut cmdline = [0u8; 2048];
        cmdline.copy_from_slice(&bytes[28..2076]);
        let tags_addr = u32_le(bytes, 2076);
        let mut name = [0u8; 16];
        name.copy_from_slice(&bytes[2080..2096]);
        let header_size = u32_le(bytes, 2096) as usize;
        let min_header = if header_version == 4 { VENDOR_HEADER_V4_LEN } else { VENDOR_HEADER_V3_LEN };
        ensure!(header_size >= min_header, "vendor_boot header_size {header_size} smaller than {min_header}");
        let dtb_size = u32_le(bytes, 2100);
        let dtb_addr = u64_le(bytes, 2104);

        let off_ramdisk = align_up(header_size, page)?;
        let all_ramdisk = section(bytes, off_ramdisk, vendor_ramdisk_size, "vendor_ramdisk")?;
        let off_dtb = off_ramdisk
            .checked_add(align_up(vendor_ramdisk_size as usize, page)?)
            .ok_or_else(|| anyhow!("dtb offset overflows"))?;
        let dtb = section(bytes, off_dtb, dtb_size, "dtb")?;

        if header_version == 3 {
            return Ok(VendorBootImage {
                header_version,
                page_size,
                kernel_addr,
                ramdisk_addr,
                cmdline,
                tags_addr,
                name,
                dtb_addr,
                dtb,
                ramdisk: all_ramdisk,
                table: Vec::new(),
                primary_index: None,
                bootconfig: Vec::new(),
            });
        }

        let table_size = u32_le(bytes, 2112);
        let entry_num = u32_le(bytes, 2116) as usize;
        let entry_size = u32_le(bytes, 2120) as usize;
        let bootconfig_size = u32_le(bytes, 2124);

        let off_table = off_dtb
            .checked_add(align_up(dtb_size as usize, page)?)
            .ok_or_else(|| anyhow!("vendor_ramdisk_table offset overflows"))?;
        let raw_table = section(bytes, off_table, table_size, "vendor_ramdisk_table")?;

        let off_bootconfig = off_table
            .checked_add(align_up(table_size as usize, page)?)
            .ok_or_else(|| anyhow!("bootconfig offset overflows"))?;
        let bootconfig = section(bytes, off_bootconfig, bootconfig_size, "bootconfig")?;

        if entry_num == 0 {
            return Ok(VendorBootImage {
                header_version,
                page_size,
                kernel_addr,
                ramdisk_addr,
                cmdline,
                tags_addr,
                name,
                dtb_addr,
                dtb,
                ramdisk: all_ramdisk,
                table: Vec::new(),
                primary_index: None,
                bootconfig,
            });
        }

        ensure!(
            entry_size >= VENDOR_RAMDISK_TABLE_ENTRY_V4_LEN,
            "vendor_ramdisk_table entry_size {entry_size} smaller than {VENDOR_RAMDISK_TABLE_ENTRY_V4_LEN}"
        );
        ensure!(
            entry_num.checked_mul(entry_size) == Some(raw_table.len()),
            "vendor_ramdisk_table size {} does not match {entry_num} * {entry_size}",
            raw_table.len()
        );

        let mut table = Vec::with_capacity(entry_num);
        for i in 0..entry_num {
            let raw = &raw_table[i * entry_size..(i + 1) * entry_size];
            let rsize = u32_le(raw, 0) as usize;
            let roff = u32_le(raw, 4) as usize;
            let rtype = u32_le(raw, 8);
            let mut rname = [0u8; 32];
            rname.copy_from_slice(&raw[12..44]);
            let mut board_id = [0u8; 64];
            board_id.copy_from_slice(&raw[44..108]);
            let end = roff.checked_add(rsize).ok_or_else(|| anyhow!("ramdisk entry {i} overflows"))?;
            let data = all_ramdisk
                .get(roff..end)
                .ok_or_else(|| anyhow!("ramdisk entry {i} ({roff}..{end}) runs past vendor_ramdisk ({})", all_ramdisk.len()))?
                .to_vec();
            table.push(VendorRamdiskEntry {
                ramdisk_type: rtype,
                ramdisk_name: rname,
                board_id,
                extra: raw[108..].to_vec(),
                data,
            });
        }

        let primary = if table.len() == 1 {
            0
        } else {
            table
                .iter()
                .position(|e| {
                    e.ramdisk_type == VENDOR_RAMDISK_TYPE_RECOVERY
                        || e.ramdisk_name.split(|&b| b == 0).next() == Some(b"recovery")
                })
                .unwrap_or(0)
        };
        let ramdisk = table[primary].data.clone();

        Ok(VendorBootImage {
            header_version,
            page_size,
            kernel_addr,
            ramdisk_addr,
            cmdline,
            tags_addr,
            name,
            dtb_addr,
            dtb,
            ramdisk,
            table,
            primary_index: Some(primary),
            bootconfig,
        })
    }

    /// Serialize back to a `VNDRBOOT` v3 or v4 image, updating the ramdisk
    /// size and (for v4) the ramdisk table offsets and sizes.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        ensure!(self.header_version == 3 || self.header_version == 4, "unsupported vendor_boot header version {}", self.header_version);
        let page = self.page_size as usize;
        ensure!(page > 0 && page.is_power_of_two(), "invalid page size {page}");

        let (all_ramdisk, raw_table, entry_num, entry_size) = if self.header_version == 3 || self.table.is_empty() {
            (self.ramdisk.clone(), Vec::new(), 0u32, 0u32)
        } else {
            let primary = self.primary_index.unwrap_or(0);
            ensure!(primary < self.table.len(), "primary_index {primary} out of range for {} entries", self.table.len());
            let esize = VENDOR_RAMDISK_TABLE_ENTRY_V4_LEN + self.table[0].extra.len();
            let mut concat = Vec::new();
            let mut table_bytes = Vec::with_capacity(self.table.len() * esize);
            for (i, entry) in self.table.iter().enumerate() {
                ensure!(
                    VENDOR_RAMDISK_TABLE_ENTRY_V4_LEN + entry.extra.len() == esize,
                    "inconsistent vendor_ramdisk_table entry extra length"
                );
                let slice = if i == primary { &self.ramdisk } else { &entry.data };
                let roff = u32::try_from(concat.len()).context("vendor_ramdisk offset")?;
                let rsize = u32::try_from(slice.len()).context("vendor_ramdisk entry size")?;
                concat.extend_from_slice(slice);
                table_bytes.extend_from_slice(&rsize.to_le_bytes());
                table_bytes.extend_from_slice(&roff.to_le_bytes());
                table_bytes.extend_from_slice(&entry.ramdisk_type.to_le_bytes());
                table_bytes.extend_from_slice(&entry.ramdisk_name);
                table_bytes.extend_from_slice(&entry.board_id);
                table_bytes.extend_from_slice(&entry.extra);
            }
            (
                concat,
                table_bytes,
                u32::try_from(self.table.len()).context("vendor_ramdisk_table entry count")?,
                u32::try_from(esize).context("vendor_ramdisk_table entry size")?,
            )
        };

        let vendor_ramdisk_size = u32::try_from(all_ramdisk.len()).context("vendor_ramdisk size")?;
        if all_ramdisk.len() > PHT110_VENDOR_RAMDISK_MAX && Sha256::digest(&self.dtb)[..] == PHT110_DTB_SHA256 {
            bail!("PHT110 LK ramdisk limit exceeded: vendor ramdisk is {vendor_ramdisk_size} bytes, maximum {PHT110_VENDOR_RAMDISK_MAX} for 17.0.0.100");
        }
        let dtb_size = u32::try_from(self.dtb.len()).context("dtb size")?;
        let header_size = if self.header_version == 4 { VENDOR_HEADER_V4_LEN } else { VENDOR_HEADER_V3_LEN } as u32;

        let mut out = Vec::new();
        out.extend_from_slice(VENDOR_BOOT_MAGIC);
        out.extend_from_slice(&self.header_version.to_le_bytes());
        out.extend_from_slice(&self.page_size.to_le_bytes());
        out.extend_from_slice(&self.kernel_addr.to_le_bytes());
        out.extend_from_slice(&self.ramdisk_addr.to_le_bytes());
        out.extend_from_slice(&vendor_ramdisk_size.to_le_bytes());
        out.extend_from_slice(&self.cmdline);
        out.extend_from_slice(&self.tags_addr.to_le_bytes());
        out.extend_from_slice(&self.name);
        out.extend_from_slice(&header_size.to_le_bytes());
        out.extend_from_slice(&dtb_size.to_le_bytes());
        out.extend_from_slice(&self.dtb_addr.to_le_bytes());

        if self.header_version == 4 {
            let table_size = u32::try_from(raw_table.len()).context("vendor_ramdisk_table size")?;
            let bootconfig_size = u32::try_from(self.bootconfig.len()).context("bootconfig size")?;
            out.extend_from_slice(&table_size.to_le_bytes());
            out.extend_from_slice(&entry_num.to_le_bytes());
            out.extend_from_slice(&entry_size.to_le_bytes());
            out.extend_from_slice(&bootconfig_size.to_le_bytes());
        }
        debug_assert_eq!(out.len(), header_size as usize);

        pad_to(&mut out, page);
        out.extend_from_slice(&all_ramdisk);
        pad_to(&mut out, page);
        out.extend_from_slice(&self.dtb);
        pad_to(&mut out, page);
        if self.header_version == 4 {
            out.extend_from_slice(&raw_table);
            pad_to(&mut out, page);
            out.extend_from_slice(&self.bootconfig);
            pad_to(&mut out, page);
        }
        Ok(out)
    }
}

impl RecoveryImage {
    pub fn read(path: &Path) -> Result<Self> {
        let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
        RecoveryImage::parse(&bytes).with_context(|| format!("read {}", path.display()))
    }

    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.starts_with(BOOT_MAGIC) {
            return BootImage::parse(bytes).map(RecoveryImage::Boot);
        }
        if bytes.starts_with(VENDOR_BOOT_MAGIC) {
            return VendorBootImage::parse(bytes).map(|vb| RecoveryImage::VendorBoot(Box::new(vb)));
        }
        bail!("image starts with neither ANDROID! nor VNDRBOOT")
    }

    pub fn partition_name(&self) -> &'static str {
        match self {
            RecoveryImage::Boot(_) => "recovery",
            RecoveryImage::VendorBoot(_) => "vendor_boot",
        }
    }

    pub fn ramdisk(&self) -> &[u8] {
        match self {
            RecoveryImage::Boot(img) => &img.ramdisk,
            RecoveryImage::VendorBoot(img) => &img.ramdisk,
        }
    }

    pub fn set_ramdisk(&mut self, ramdisk: Vec<u8>) {
        match self {
            RecoveryImage::Boot(img) => img.ramdisk = ramdisk,
            RecoveryImage::VendorBoot(img) => img.ramdisk = ramdisk,
        }
    }

    pub fn kernel_len(&self) -> usize {
        match self {
            RecoveryImage::Boot(img) => img.kernel.len(),
            RecoveryImage::VendorBoot(_) => 0,
        }
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        match self {
            RecoveryImage::Boot(img) => img.to_bytes(),
            RecoveryImage::VendorBoot(img) => img.to_bytes(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_v4(entries: Vec<VendorRamdiskEntry>, primary: Option<usize>) -> VendorBootImage {
        let mut cmdline = [0u8; 2048];
        cmdline[..21].copy_from_slice(b"bootopt=64S3,32N2,64N");
        let ramdisk = primary.map_or_else(|| b"single-ramdisk".to_vec(), |idx| entries[idx].data.clone());
        VendorBootImage {
            header_version: 4,
            page_size: 4096,
            kernel_addr: 0x4000_0000,
            ramdisk_addr: 0x66f0_0000,
            cmdline,
            tags_addr: 0x47c8_0000,
            name: *b"pht110\0\0\0\0\0\0\0\0\0\0",
            dtb_addr: 0x47c8_0000,
            dtb: vec![0xd0, 0x0d, 0xfe, 0xed, 1, 2, 3],
            ramdisk,
            table: entries,
            primary_index: primary,
            bootconfig: b"androidboot.hardware = \"mt6985\"\n".to_vec(),
        }
    }

    #[test]
    fn vendor_boot_v4_single_entry_round_trips_and_updates_ramdisk_size() {
        let entry = VendorRamdiskEntry {
            ramdisk_type: 1,
            ramdisk_name: [0; 32],
            board_id: [0; 64],
            extra: Vec::new(),
            data: b"original-ramdisk-bytes".to_vec(),
        };
        let img = sample_v4(vec![entry], Some(0));
        let raw = img.to_bytes().unwrap();
        let mut parsed = VendorBootImage::parse(&raw).unwrap();
        assert_eq!(parsed, img);
        assert_eq!(parsed.to_bytes().unwrap(), raw, "unchanged repack is byte-for-byte identical");

        parsed.ramdisk = b"patched-skyward-ramdisk-with-more-bytes".to_vec();
        let rebuilt = VendorBootImage::parse(&parsed.to_bytes().unwrap()).unwrap();
        assert_eq!(rebuilt.ramdisk, b"patched-skyward-ramdisk-with-more-bytes");
        assert_eq!(rebuilt.table[0].data, b"patched-skyward-ramdisk-with-more-bytes");
        assert_eq!(rebuilt.dtb, img.dtb);
        assert_eq!(rebuilt.bootconfig, img.bootconfig);
    }

    #[test]
    fn vendor_boot_v4_multi_entry_selects_recovery_and_preserves_platform_ramdisk() {
        let platform = VendorRamdiskEntry {
            ramdisk_type: 1,
            ramdisk_name: *b"platform\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
            board_id: [0; 64],
            extra: Vec::new(),
            data: b"platform-ko-modules".to_vec(),
        };
        let recovery = VendorRamdiskEntry {
            ramdisk_type: VENDOR_RAMDISK_TYPE_RECOVERY,
            ramdisk_name: *b"recovery\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
            board_id: [0; 64],
            extra: Vec::new(),
            data: b"stock-recovery-ramdisk".to_vec(),
        };
        let img = sample_v4(vec![platform.clone(), recovery], Some(1));
        let mut parsed = RecoveryImage::parse(&img.to_bytes().unwrap()).unwrap();
        assert_eq!(parsed.partition_name(), "vendor_boot");
        assert_eq!(parsed.ramdisk(), b"stock-recovery-ramdisk");
        parsed.set_ramdisk(b"skyward-recovery-ramdisk-new".to_vec());
        let RecoveryImage::VendorBoot(back) = RecoveryImage::parse(&parsed.to_bytes().unwrap()).unwrap() else {
            panic!("expected VendorBoot");
        };
        assert_eq!(back.primary_index, Some(1));
        assert_eq!(back.table[0].data, platform.data, "platform ramdisk stays intact");
        assert_eq!(back.ramdisk, b"skyward-recovery-ramdisk-new");
    }

    #[test]
    fn vendor_boot_v3_round_trips() {
        let mut v3 = sample_v4(Vec::new(), None);
        v3.header_version = 3;
        v3.bootconfig.clear();
        let bytes = v3.to_bytes().unwrap();
        let back = VendorBootImage::parse(&bytes).unwrap();
        assert_eq!(back, v3);
    }
}
