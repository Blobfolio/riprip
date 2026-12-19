/*!
# Rip Rip Hooray: Lookup and Syndrome.
*/

use crate::{
	cache_path,
	CACHE_SCRATCH,
	ctdb_lookup_path,
	fetch,
	macros::log,
	RipOptions,
	SAMPLES_PER_SECTOR,
};
use cdtoc::{
	CtdbLookup,
	CtdbLookupEntry,
	CtdbParityData,
	CtdbParityFingerprint,
	Toc,
};
use std::{
	num::NonZeroU16,
	ops::Range,
};



#[derive(Debug)]
/// # CTDB Lookup Entry.
///
/// This largely matches `CtdbLookupEntry`, but includes the data and pairs
/// track checksums with their sample ranges.
pub(super) struct Entry {
	/// # Entry ID.
	id: u64,

	/// # Checksum Confidence.
	confidence: NonZeroU16,

	/// # Full Disc Checksum.
	pub(super) disc_checksum: u32,

	/// # Track Sample Ranges and Checksums.
	pub(super) checks: Vec<(Range<usize>, u32)>,

	/// # Parity Syndrome (First Channel Lane).
	reference: CtdbParityFingerprint,

	/// # Parity Data.
	pub(super) parity_data: CtdbParityData,
}

impl Entry {
	#[must_use]
	/// # CTDB Lookup.
	///
	/// Fetch and parse the album record from the CUETools database, and tease
	/// out and return the qualifying entries with their parity data, if any.
	pub(super) fn lookup(toc: &Toc, opts: &RipOptions) -> Option<Vec<Self>> {
		let lookup = fetch_lookup(toc)?;
		let min_confidence = u16::from(opts.confidence());
		let leadin = (toc.audio_leadin() as usize) * usize::from(SAMPLES_PER_SECTOR);
		let mut entries: Vec<Self> = lookup.entries()
			.iter()
			.filter_map(|e| {
				if e.has_parity_data() && e.confidence().get() < min_confidence {
					log!(
						@trace
						"Skipping CTDB parity entry {}; confidence {} is less than minimum ({min_confidence}).",
						e.id(),
						e.confidence(),
					);
					return None;
				}
				let data = fetch_parity(e)?;
				let checks = toc.audio_tracks()
					.zip(e.track_checksums().iter().copied())
					.filter_map(|(track, crc)|
						// Zero is treated like "no checksum".
						if crc == 0 {
							std::hint::cold_path();
							None
						}
						else {
							let rng = track.sector_range();
							let start = ((rng.start as usize) * usize::from(SAMPLES_PER_SECTOR)).checked_sub(leadin)?;
							let end = ((rng.end as usize) * usize::from(SAMPLES_PER_SECTOR)).checked_sub(leadin)?;
							Some((start..end, crc))
						}
					)
					.collect();
				Some(Self {
					id: e.id(),
					confidence: e.confidence(),
					disc_checksum: e.disc_checksum(),
					checks,
					reference: e.parity_fingerprint(),
					parity_data: data,
				})
			})
			.collect();

		if entries.is_empty() { return None; }
		entries.sort_by_key(|entry| std::cmp::Reverse(entry.confidence));
		Some(entries)
	}
}

impl Entry {
	#[must_use]
	/// # Entry ID.
	pub(super) const fn id(&self) -> u64 { self.id }

	#[must_use]
	/// # Confidence.
	pub(super) const fn confidence(&self) -> NonZeroU16 { self.confidence }

	#[must_use]
	/// # Disc Checksum.
	pub(super) const fn disc_checksum(&self) -> u32 { self.disc_checksum }

	#[must_use]
	/// # Track Sample Ranges and Checksums.
	pub(super) const fn checks(&self) -> &[(Range<usize>, u32)] {
		self.checks.as_slice()
	}

	#[must_use]
	/// # Parity URL.
	pub(super) const fn parity_data(&self) -> &CtdbParityData { &self.parity_data }

	#[must_use]
	/// # Reference Syndrome.
	pub(super) const fn reference(&self) -> &CtdbParityFingerprint { &self.reference }
}

#[cfg(test)]
impl Entry {
	/// # Mock Up Entry.
	pub(super) fn test_record(
		pcm: &[u16],
		geometry: super::repair::Geometry,
		parity_data: CtdbParityData,
		offset: isize,
		split: usize,
	) -> Self {
		use crate::rip::ctdb::pcm_frame;

		/// # Samples to Bytes.
		fn bytes(pcm: &[u16]) -> Vec<u8> {
			pcm.as_chunks::<2>().0.iter().flat_map(|&frame| pcm_frame(frame)).collect()
		}

		/// # CRC32 Wrapper.
		fn crc(pcm: &[u16], range: std::ops::Range<usize>) -> u32 {
			crc32fast::hash(&bytes(&pcm[2 * range.start..2 * range.end]))
		}

		let window = geometry.window(offset);
		let pivot = split.checked_add_signed(offset).expect("test boundary in range");
		Self {
			id: 1,
			confidence: NonZeroU16::new(12).unwrap(),
			disc_checksum: crc(pcm, window.clone()),
			checks: vec![
				(0..split, crc(pcm, window.start..pivot)),
				(split..pcm.len() / 2, crc(pcm, pivot..window.end)),
			],
			reference: CtdbParityFingerprint::Npar8([0_u16; 8]),
			parity_data,
		}
	}
}



#[must_use]
/// # Fetch/Parse Lookup.
fn fetch_lookup(toc: &Toc) -> Option<CtdbLookup> {
	let dst = ctdb_lookup_path(toc).ok()?;
	let raw = fetch(&dst, Some(toc.ctdb_lookup_url()))?;

	let Ok(xml) = std::str::from_utf8(&raw) else {
		std::hint::cold_path();
		log!(@trace [raw] "Raw CTDB lookup contains invalid UTF-8.");
		return None;
	};
	CtdbLookup::from_xml(xml, toc).ok()
}

#[must_use]
/// # Fetch/Parse Parity Data.
fn fetch_parity(entry: &CtdbLookupEntry) -> Option<CtdbParityData> {
	let url = entry.parity_data_url()?;
	let dst = cache_path(format!("{CACHE_SCRATCH}/ctdb-parity__{}.bin", entry.id())).ok()?;
	let raw = fetch(&dst, Some(&url))?;

	let Some(data) = entry.parity_fingerprint().parse_parity_data(&raw) else {
		std::hint::cold_path();
		log!(@trace [url, raw] "Unable to parse CTDB parity data.");
		return None;
	};
	Some(data)
}
