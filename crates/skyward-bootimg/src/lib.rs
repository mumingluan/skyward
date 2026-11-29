//! Android boot and vendor_boot images with header version 3 or 4, the newc
//! archives their ramdisks are, and the unsigned AVB hash footer that ends
//! a recovery or vendor_boot partition: read, changed and written again, by
//! the image packer on a computer and by the recovery on the phone.

pub mod avb;
mod image;
mod ramdisk;

pub use image::{BootImage, RecoveryImage, VendorBootImage, BOOT_MAGIC, VENDOR_BOOT_MAGIC};
pub use ramdisk::{lz4_legacy, Entry, Ramdisk};
