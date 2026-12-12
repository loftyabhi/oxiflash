// OxiFlash - Rufus-inspired bootable USB creator for Linux
// Copyright (C) 2026 OxiFlash contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Multi-pass O_DIRECT destructive bad-block pattern writer and verifier.

use std::os::unix::io::RawFd;
use std::time::Instant;

use crate::direct_io::{
    fdatasync_fd, flush_and_drop_cache, pread_all, pwrite_all, AlignedBuf, DirectIoGuard,
    RateTracker,
};
use crate::gpt::SECTOR_SIZE;
use crate::pipeline::{CancelToken, WriteError, CHUNK_SIZE};

const FDATASYNC_INTERVAL: u64 = 32 * 1024 * 1024;
const PATTERNS: [u8; 4] = [0x55, 0xaa, 0xff, 0x00];
const MAX_REPORTED_LBAS: usize = 16;

/// Configuration for a destructive bad-block scan.
#[derive(Clone)]
pub struct BadBlockConfig {
    pub passes: u8,
    pub cancel: CancelToken,
    pub force_direct_regular: bool,
    pub sector_size: u64,
}

impl Default for BadBlockConfig {
    fn default() -> Self {
        Self {
            passes: 1,
            cancel: CancelToken::new(),
            force_direct_regular: false,
            sector_size: SECTOR_SIZE,
        }
    }
}

/// Summary and failing LBA sample from a bad-block scan.
#[derive(Clone, Debug)]
pub struct BadBlockResult {
    pub passes: u8,
    pub bytes_tested: u64,
    pub bad_sectors: u64,
    pub bad_lbas: Vec<u64>,
    pub duration_s: f64,
    pub write_mbps: f64,
    pub verify_mbps: f64,
    pub direct_io: bool,
}

fn find_bad_sectors_in_chunk(
    buf: &[u8],
    base_offset: u64,
    pattern: u8,
    sector_size: u64,
    bad_sectors: &mut u64,
    bad_lbas: &mut Vec<u64>,
) {
    // Fast-path word scan before checking individual sectors.
    if buf.iter().all(|&b| b == pattern) {
        return;
    }
    let ssz = sector_size as usize;
    for (idx, sector) in buf.chunks_exact(ssz).enumerate() {
        if sector.iter().any(|&b| b != pattern) {
            *bad_sectors += 1;
            if bad_lbas.len() < MAX_REPORTED_LBAS {
                bad_lbas.push(base_offset / sector_size + idx as u64);
            }
        }
    }
}

/// Run `1..=4` sequential pattern write-and-verify passes over `0..disk_bytes` using O_DIRECT.
pub fn run_bad_blocks(
    target_fd: RawFd,
    disk_bytes: u64,
    cfg: &BadBlockConfig,
    mut on_first_write: impl FnMut(),
    mut on_progress: impl FnMut(&str, Option<f64>),
) -> Result<BadBlockResult, WriteError> {
    if cfg.cancel.is_cancelled() {
        return Err(WriteError::Cancelled);
    }
    if !(1..=4).contains(&cfg.passes) {
        return Err(WriteError::InvalidInput("Bad-block pass count must be between 1 and 4.".into()));
    }
    let ssz = if cfg.sector_size == 4096 { 4096 } else { SECTOR_SIZE };
    let aligned_total = (disk_bytes / ssz) * ssz;
    if aligned_total < ssz {
        return Err(WriteError::InvalidInput("Target device is too small for bad-block testing.".into()));
    }

    on_first_write();
    let guard = DirectIoGuard::enter(target_fd, cfg.force_direct_regular);
    let mut buf = AlignedBuf::new(CHUNK_SIZE)?;

    let t_start = Instant::now();
    let mut total_write_s = 0.0f64;
    let mut total_verify_s = 0.0f64;
    let mut bad_sectors = 0u64;
    let mut bad_lbas = Vec::new();
    let total_work = aligned_total * (cfg.passes as u64) * 2;
    let mut work_done = 0u64;

    for pass_idx in 0..cfg.passes {
        let pattern = PATTERNS[pass_idx as usize];
        let pass_num = pass_idx + 1;
        buf.as_mut_slice().fill(pattern);

        // --- Write pass ---
        let mut tracker = RateTracker::new(15.0);
        let t_wr = Instant::now();
        let mut since_sync = 0u64;
        let mut off = 0u64;
        while off < aligned_total {
            if cfg.cancel.is_cancelled() {
                return Err(WriteError::Cancelled);
            }
            let len = ((aligned_total - off) as usize).min(CHUNK_SIZE);
            pwrite_all(target_fd, &buf.as_slice()[..len], off)?;
            since_sync += len as u64;
            if since_sync >= FDATASYNC_INTERVAL {
                fdatasync_fd(target_fd)?;
                since_sync = 0;
            }
            off += len as u64;
            work_done += len as u64;
            let rate = tracker.update(off) / (1024.0 * 1024.0);
            let frac = work_done as f64 / total_work as f64;
            let pass_pct = (off as f64 / aligned_total as f64) * 100.0;
            on_progress(
                &format!("Bad-block pass {pass_num}/{} writing (0x{pattern:02X}): {pass_pct:.0}% ({rate:.1} MB/s)", cfg.passes),
                Some(frac),
            );
        }
        flush_and_drop_cache(target_fd)?;
        total_write_s += t_wr.elapsed().as_secs_f64();

        // --- Read-verify pass ---
        let mut v_tracker = RateTracker::new(15.0);
        let t_rd = Instant::now();
        off = 0;
        while off < aligned_total {
            if cfg.cancel.is_cancelled() {
                return Err(WriteError::Cancelled);
            }
            let len = ((aligned_total - off) as usize).min(CHUNK_SIZE);
            let slice = &mut buf.as_mut_slice()[..len];
            pread_all(target_fd, slice, off)?;
            find_bad_sectors_in_chunk(slice, off, pattern, ssz, &mut bad_sectors, &mut bad_lbas);
            off += len as u64;
            work_done += len as u64;
            let rate = v_tracker.update(off) / (1024.0 * 1024.0);
            let frac = work_done as f64 / total_work as f64;
            let pass_pct = (off as f64 / aligned_total as f64) * 100.0;
            on_progress(
                &format!("Bad-block pass {pass_num}/{} verifying: {pass_pct:.0}% ({rate:.1} MB/s)", cfg.passes),
                Some(frac),
            );
            if bad_sectors >= 256 {
                break;
            }
        }
        total_verify_s += t_rd.elapsed().as_secs_f64();
        if bad_sectors > 0 {
            break;
        }
    }

    let duration_s = t_start.elapsed().as_secs_f64();
    let total_mib = (aligned_total * cfg.passes as u64) as f64 / (1024.0 * 1024.0);
    let write_mbps = if total_write_s > 0.0 { total_mib / total_write_s } else { 0.0 };
    let verify_mbps = if total_verify_s > 0.0 { total_mib / total_verify_s } else { 0.0 };

    if bad_sectors > 0 {
        let lba_list: Vec<String> = bad_lbas.iter().map(|l| l.to_string()).collect();
        return Err(WriteError::Verification(format!(
            "Bad-block check found {bad_sectors} bad sector(s) (first LBAs: {})",
            lba_list.join(", ")
        )));
    }

    Ok(BadBlockResult {
        passes: cfg.passes,
        bytes_tested: aligned_total,
        bad_sectors: 0,
        bad_lbas,
        duration_s,
        write_mbps,
        verify_mbps,
        direct_io: guard.active,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_sector_scanner_identifies_corrupt_lbas() {
        let mut chunk = vec![0x55u8; 4096];
        // Corrupt sectors 2 and 5
        chunk[2 * 512 + 10] = 0x54;
        chunk[5 * 512 + 511] = 0x00;
        let mut count = 0u64;
        let mut lbas = Vec::new();
        find_bad_sectors_in_chunk(&chunk, 1024 * 512, 0x55, SECTOR_SIZE, &mut count, &mut lbas);
        assert_eq!(count, 2);
        assert_eq!(lbas, vec![1026, 1029]);
    }
}
