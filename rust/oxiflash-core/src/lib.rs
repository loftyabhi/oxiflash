// OxiFlash - Rufus-inspired bootable USB creator for Linux
// Copyright (C) 2026 OxiFlash contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Rust core for OxiFlash: device filtering, GPT/FAT32 streaming,
//! multi-core SHA-256 hashing, O_DIRECT pipelining, and parallel verification.

pub mod badblocks;
pub mod bcd;
pub mod bootrecords;
pub mod devices;
pub mod direct_io;
pub mod fat32;
pub mod gpt;
pub mod iso;
pub mod mbr;
pub mod ntfs;
pub mod pipeline;
pub mod sha256;
pub mod wim;
pub mod writer;
