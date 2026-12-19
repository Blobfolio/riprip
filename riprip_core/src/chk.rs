/*!
# Rip Rip Hooray: Checksums
*/

use crate::{
	BYTES_PER_SAMPLE,
	cache_path,
	cache_prefix,
	CACHE_SCRATCH,
	ctdb_lookup_path,
	fetch,
	macros::log,
	RipSample,
	SAMPLE_OVERREAD,
	SAMPLES_PER_SECTOR,
};
use crc32fast::Hasher as Crc;
use cdtoc::{
	AccurateRipTrackChecksums,
	CtdbTrackChecksums,
	Toc,
	Track,
};
use dactyl::{
	NiceU8,
	NiceU16,
};
use std::{
	cmp::Ordering,
	fmt,
	num::{
		NonZeroU8,
		NonZeroU16,
		Wrapping,
	},
	sync::{
		Arc,
		Mutex,
	},
};

/// # Maximum CTDB Offset Shift (in bytes).
const CTDB_WIGGLE: usize = CTDB_WIGGLE_SAMPLES * BYTES_PER_SAMPLE as usize;

/// # Maximum CTDB Offset Shift (in samples).
const CTDB_WIGGLE_SAMPLES: usize = SAMPLE_OVERREAD as usize;



#[derive(Debug, Clone, Copy)]
/// # AccurateRip Track Verification.
///
/// This struct is used to represent the AccurateRip match(es) for a track,
/// if any.
pub(crate) struct AccurateRipVerification {
	/// # Version One.
	v1: RipChecksum<u8>,

	/// # Version Two.
	v2: RipChecksum<u8>,
}

impl fmt::Display for AccurateRipVerification {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			f,
			"{v1:02}+{v2:02}",
			v1=self.v1().confidence(),
			v2=self.v2().confidence(),
		)
	}
}

impl AccurateRipVerification {
	/// # Combined Confidence.
	pub(crate) const fn confidence(&self) -> Option<NonZeroU8> {
		let confidence = self.v1.confidence + self.v2.confidence;
		if RipChecksum::<u8>::MAX.get() <= confidence {
			Some(RipChecksum::<u8>::MAX)
		}
		else { NonZeroU8::new(confidence) }
	}

	/// # Has Confidence?
	///
	/// Returns `true` if the combined confidence meets or exceeds the target.
	pub(crate) const fn has_confidence(&self, confidence: u8) -> bool {
		confidence <= self.v1.confidence() + self.v2.confidence()
	}

	/// # Version One.
	pub(crate) const fn v1(&self) -> RipChecksum<u8> { self.v1 }

	/// # Version Two.
	pub(crate) const fn v2(&self) -> RipChecksum<u8> { self.v2 }
}

impl AccurateRipVerification {
	/// # Verify w/ AccurateRip.
	///
	/// This will download and cache the checksums from AccurateRip's servers,
	/// then see if the track matches.
	///
	/// AccurateRip switched up checksum formats somewhere along the way, but
	/// both provide statistical confidence, so this will check for and return
	/// each.
	///
	/// The computations are non-standard, but are more or less the sum of the
	/// product of each sample pair (in byte form) and its relative index. All
	/// data is factored, except the first `2939` samples of the first track,
	/// and last `2941` samples of the last track.
	///
	/// AccurateRip only publishes checksums after they have been confirmed, so
	/// even a value of one provides reasonable statistical certainty of
	/// correctness.
	///
	/// AccurateRip is pressing-specific and their database only accepts
	/// submissions from two Windows-only programs, so the match pool is
	/// limited compared to CUETools.
	pub(crate) fn verify(
		toc: &Toc,
		track: Track,
		data: &[RipSample],
		quiet: bool,
	) -> Option<Self> {
		// Short-circuit: does not apply to HTOA.
		let (start, end) = track.accuraterip_skip_len()?;

		// Fetch/cache the checksums.
		let chk = fetch_accuraterip_checksums(toc, track, quiet)?;

		// Figure out which samples we need to crunch.
		let rng = usize::from(start)..data.len().saturating_sub(usize::from(end));
		if rng.is_empty() {
			if ! quiet {
				log!(
					@trace [rng]
					"Track {} is not long enough for AccurateRip checksumming.",
					track.number(),
				);
			}
			return None;
		}

		// Crunch!
		let mut crc1 = Wrapping(0_u64); // Version #1.
		let mut crc2 = Wrapping(0_u64); // Version #2.

		for (idx, sample) in data.iter().enumerate() {
			if rng.contains(&idx) {
				let sample = sample.as_array();
				let v = Wrapping(u64::from_le_bytes([
					sample[0], sample[1], sample[2], sample[3], 0, 0, 0, 0,
				]));

				let k = Wrapping(idx as u64 + 1);
				let kv = k * v;

				crc1 += kv;
				crc2 += (kv.0 >> 32) + (kv.0 & 0xFFFF_FFFF);
			}
		}

		// Sixty-four bits were only used to help with overflow; the final checksum
		// only uses half that much.
		let crc1 = (crc1.0 & 0xFFFF_FFFF) as u32;
		let crc2 = (crc2.0 & 0xFFFF_FFFF) as u32;

		// Convert to confidences.
		let conf1 = chk.get(&crc1).copied().map_or(0, NonZeroU8::get);
		let conf2 = chk.get(&crc2).copied().map_or(0, NonZeroU8::get);

		// Put 'em together.
		let out = Self {
			v1: RipChecksum::<u8>::new(crc1, 0, conf1),
			v2: RipChecksum::<u8>::new(crc2, 0, conf2),
		};

		if ! quiet {
			log!(
				@debug
				"Finished AccurateRip verification for track {}.\n  V1 {:?}\n  V2 {:?}",
				track.number(),
				out.v1(),
				out.v2(),
			);
		}

		// Done!
		Some(out)
	}
}



#[derive(Debug, Clone)]
/// # CTDB Track Verification.
///
/// This struct is used to represent the CTDB match(es) for a track,
/// if any.
pub(crate) struct CtdbVerification {
	/// # Matched Checksums.
	///
	/// Ordered by offset ascending, confidence descending.
	set: Vec<RipChecksum<u16>>,
}

impl fmt::Display for CtdbVerification {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(
			f,
			"{:03}",
			self.confidence().map_or(0, NonZeroU16::get)
		)
	}
}

impl CtdbVerification {
	/// # Combined Confidence.
	pub(crate) const fn confidence(&self) -> Option<NonZeroU16> {
		let mut confidence = 0_u16;
		let mut slice = self.set.as_slice();
		while let [ next, rest @ .. ] = slice {
			confidence = confidence.saturating_add(next.confidence());
			slice = rest;
		}

		if RipChecksum::<u16>::MAX.get() <= confidence {
			Some(RipChecksum::<u16>::MAX)
		}
		else { NonZeroU16::new(confidence) }
	}

	/// # Has Confidence?
	///
	/// Returns `true` if the combined confidence meets or exceeds the target.
	pub(crate) const fn has_confidence(&self, confidence: u16) -> bool {
		let mut total = 0_u16;
		let mut slice = self.set.as_slice();
		while let [ next, rest @ .. ] = slice {
			total = total.saturating_add(next.confidence());
			if confidence <= total { return true; }
			slice = rest;
		}
		false
	}
}

impl CtdbVerification {
	/// # Verify w/ CUETools.
	///
	/// This will download and cache the checksums from CUETools's servers,
	/// then see if the track matches.
	///
	/// Unlike AccurateRip, CUETools checksums are standard CRC32 hashes of the
	/// full track byte stream, except for the first and last track, which
	/// ignore the leading `5880` and trailing `5880..=11172` samples
	/// respectively.
	///
	/// The end-trim's variability comes from a quirk of the parity data
	/// CUETools collects, which requires the disc-wide data be evenly
	/// divisible by ten sectors. (That parity data isn't relevant here, but
	/// is pretty cool!)
	///
	/// Because CRC32sums can be _combined_, it is computationally feasible to
	/// search for matches at _different_ offsets (e.g. across pressings),
	/// which greatly increases the size of the potential match pool.
	///
	/// Most pressings will be within a thousand or so samples of one another,
	/// so there isn't much point shifting data too much. Rip Rip checks
	/// `±5880` to ensure the full ignored region at the start is testable.
	///
	/// Shifting works best when the adjacent track data is known, which we
	/// can accommodate since we overrip tracks by 10 sectors on either side
	/// anyway. (Depending on the overlap some samples from those 20 sectors
	/// won't have been read, but most should be, and null samples should be
	/// good enough for the rest.)
	///
	/// Speaking of, the `data` passed to this method is the _full_ rip range,
	/// not just the track portion.
	///
	/// Also of note: CUETools submissions are published more or less
	/// immediately and require no second opinion, so this method will return
	/// `0` for any value less than `2` to avoid confusion.
	pub(crate) fn verify(toc: &Toc, track: Track, data: &[RipSample], quiet: bool)
	-> Option<Self> {
		let (gap_start, gap_end) = track.ctdb_skip_len()?;

		// Fetch/cache the checksums.
		let mut checksums = fetch_ctdb_checksums(toc, track, quiet)?;

		// Our data range is the track with ten extra sectors on either end. We
		// need to keep that padding in byte form, as well as the portions of
		// the track that might get shifted off or are ignored. That works out
		// to `max-shift * 2`, with a bit extra for the first and last track to
		// account for their ignored regions.
		let prefix = CTDB_WIGGLE_SAMPLES * 2 + usize::from(gap_start);
		let suffix = CTDB_WIGGLE_SAMPLES * 2 + usize::from(gap_end);

		// Prefix and suffix are in samples, but it will also be handy to know
		// how many bytes are being ignored for the start and end, so let's
		// calculate that now.
		let ignore_first = usize::from(gap_start * BYTES_PER_SAMPLE);
		let ignore_last = usize::from(gap_end * BYTES_PER_SAMPLE);

		// Before we start slicing, make sure there is at least one sector's
		// worth of data to shove in the middle, or it's too short to bother
		// with.
		if data.len() < prefix + suffix + usize::from(SAMPLES_PER_SECTOR) {
			if ! quiet {
				log!(
					@trace [data.len()]
					"Track {} is not long enough for CUETools checksumming.",
					track.number(),
				);
			}
			return None;
		}

		// Carve it up! We need to keep the start and end in byte form so they
		// can be dynamically resliced, but everything else (the middle) can be
		// immediately crunched into a CRC32 since it will always be present at
		// any offset.
		let mut start = Vec::new();
		start.reserve_exact(prefix * usize::from(BYTES_PER_SAMPLE));
		let mut middle = Crc::new();
		let mut end = Vec::new();
		end.reserve_exact(suffix * usize::from(BYTES_PER_SAMPLE));
		let end_starts = data.len() - suffix;
		for (k, sample) in data.iter().enumerate() {
			if k < prefix { start.extend_from_slice(sample.as_slice()); }
			else if k < end_starts { middle.update(sample.as_slice()); }
			else { end.extend_from_slice(sample.as_slice()); }
		}

		// Check the zero shift first.
		let mut out = Vec::<RipChecksum<u16>>::new();
		let mut crc = Crc::new();
		crc.update(&start[CTDB_WIGGLE + ignore_first..]);
		crc.combine(&middle);
		crc.update(&end[..end.len() - CTDB_WIGGLE - ignore_last]);
		let crc = crc.finalize();

		// Check it!
		let zero = RipChecksum::<u16>::new(
			crc,
			0,
			checksums.remove(&crc).map_or(0, NonZeroU16::get),
		);

		if zero.confidence() != 0 { out.push(zero); }

		// Using two threads — one for each direction — strikes a good balance
		// between performance and complexity. We do have to rewrap our
		// variables, though, to maintain mutability across threads.
		if ! checksums.is_empty() {
			let checksums = Arc::new(Mutex::new(checksums));
			std::thread::scope(|s| {
				let a = s.spawn(|| chk_ctdb_neg(
					(ignore_first, ignore_last),
					start.as_slice(),
					&middle,
					end.as_slice(),
					&checksums,
				));
				let b = s.spawn(|| chk_ctdb_pos(
					(ignore_first, ignore_last),
					start.as_slice(),
					&middle,
					end.as_slice(),
					&checksums,
				));

				if let Ok(mut a) = a.join() { out.append(&mut a); }
				if let Ok(mut b) = b.join() { out.append(&mut b); }
			});
		}

		// If we found no matches, log the zero-offset result.
		if out.is_empty() {
			if ! quiet {
				log!(
					@debug
					"Finished CUETools verification for track {}.\n  {zero:?}",
					track.number(),
				);
			}
		}
		else {
			// Sort the results.
			out.sort_by(|a, b| match a.offset().cmp(&b.offset()) {
				Ordering::Equal => b.confidence().cmp(&a.confidence()),
				cmp => cmp,
			});

			// Log the results.
			if ! quiet {
				log!(
					@debug
					"Finished CUETools verification for track {}.\n  {:?}",
					track.number(),
					oxford_join::join!(@Debug "\n  ", out.iter()),
				);
			}
		}

		Some(Self { set: out })
	}
}



#[derive(Clone, Copy)]
/// # Single Checksum Match.
///
/// This struct holds the details for a single checksum match, which may be
/// zero.
pub(crate) struct RipChecksum<T> {
	/// # Checksum.
	chk: u32,

	/// # Offset.
	offset: i16,

	/// # Confidence.
	confidence: T,
}

/// # Helper: Checksums by Type.
///
/// AccurateRip uses 2-digit `u8`, CTDB uses 3-digit `u16`.
macro_rules! chk {
	( $( $ty:tt $nz:tt $nice:tt $max:literal, )+ ) => ($(
		impl fmt::Debug for RipChecksum<$ty> {
			#[inline]
			fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
				write!(
					f,
					"{chk:08x} [{sign}{offset}] confidence {conf}",
					chk=self.chk(),
					sign=if self.offset.is_negative() { "-" } else { "+" },
					offset=NiceU16::from(self.offset().unsigned_abs()),
					conf=$nice::from(self.confidence()),
				)
			}
		}

		impl RipChecksum<$ty> {
			/// # Max Confidence.
			const MAX: $nz =$nz::new($max).unwrap();

			/// # New.
			const fn new(chk: u32, offset: i16, mut confidence: $ty) -> Self {
				if Self::MAX.get() < confidence { confidence = Self::MAX.get(); }
				Self { chk, offset, confidence }
			}

			/// # Checksum.
			pub(crate) const fn chk(self) -> u32 { self.chk }

			/// # Confidence.
			pub(crate) const fn confidence(self) -> $ty {
				if Self::MAX.get() <= self.confidence { Self::MAX.get() }
				else { self.confidence }
			}

			/// # Offset.
			pub(crate) const fn offset(self) -> i16 { self.offset }
		}
	)+);
}

chk! {
	u8  NonZeroU8  NiceU8   99,
	u16 NonZeroU16 NiceU16 999,
}



#[expect(
	clippy::cast_possible_truncation,
	clippy::cast_possible_wrap,
	reason = "False positive.",
)]
/// # CTDB Offset Checksumming (Negative).
///
/// Look for additional checksum matches for a track by offsetting the data
/// up to `CTDB_WIGGLE_SAMPLES`, negatively.
fn chk_ctdb_neg(
	ignore: (usize, usize),
	start: &[u8],
	middle: &crc32fast::Hasher,
	end: &[u8],
	checksums: &Arc<Mutex<CtdbTrackChecksums>>,
) -> Vec<RipChecksum<u16>> {
	let mut out = Vec::new();

	for shift in 1..=CTDB_WIGGLE_SAMPLES {
		// We're stepping in samples, but working in bytes.
		let shift = shift * usize::from(BYTES_PER_SAMPLE);
		let mut crc = Crc::new();
		crc.update(&start[CTDB_WIGGLE + ignore.0 - shift..]);
		crc.combine(middle);
		// The max shift won't include any end.
		if shift < CTDB_WIGGLE {
			crc.update(&end[..end.len() - CTDB_WIGGLE - ignore.1 - shift]);
		}

		// Check it!
		if let Ok(mut tmp) = checksums.lock() {
			let crc = crc.finalize();
			if tmp.is_empty() { break; }
			else if let Some(v) = tmp.remove(&crc) {
				drop(tmp); // Be a good neighbor and drop the borrow ASAP.

				out.push(RipChecksum::<u16>::new(
					crc,
					-(shift.wrapping_div(usize::from(BYTES_PER_SAMPLE)) as i16),
					v.get(),
				));
			}
		}
	}

	out
}

#[expect(
	clippy::cast_possible_truncation,
	clippy::cast_possible_wrap,
	reason = "False positive.",
)]
/// # CTDB Offset Checksumming (Positive).
///
/// Look for additional checksum matches for a track by offsetting the data
/// up to `CTDB_WIGGLE_SAMPLES`.
fn chk_ctdb_pos(
	ignore: (usize, usize),
	start: &[u8],
	middle: &crc32fast::Hasher,
	end: &[u8],
	checksums: &Arc<Mutex<CtdbTrackChecksums>>,
) -> Vec<RipChecksum<u16>> {
	let mut out = Vec::new();

	for shift in 1..=CTDB_WIGGLE_SAMPLES {
		// We're stepping in samples, but working in bytes.
		let shift = shift * usize::from(BYTES_PER_SAMPLE);

		let mut crc = Crc::new();
		// The max shift won't include any start.
		if shift < CTDB_WIGGLE {
			crc.update(&start[CTDB_WIGGLE + ignore.0 + shift..]);
		}
		crc.combine(middle);
		crc.update(&end[..end.len() - CTDB_WIGGLE - ignore.1 + shift]);

		// Check it!
		if let Ok(mut tmp) = checksums.lock() {
			let crc = crc.finalize();
			if tmp.is_empty() { break; }
			else if let Some(v) = tmp.remove(&crc) {
				drop(tmp); // Be a good neighbor and drop the borrow ASAP.

				out.push(RipChecksum::<u16>::new(
					crc,
					shift.wrapping_div(usize::from(BYTES_PER_SAMPLE)) as i16,
					v.get(),
				));
			}
		}
	}

	out
}

#[expect(clippy::option_if_let_else, reason = "No.")]
#[must_use]
/// # Fetch/Parse AccurateRip Checksums.
fn fetch_accuraterip_checksums(
	toc: &Toc,
	track: Track,
	quiet: bool,
) -> Option<AccurateRipTrackChecksums> {
	let ar = toc.accuraterip_id();
	let dst = cache_path(format!("{CACHE_SCRATCH}/{}__chk-ar.bin", cache_prefix(toc))).ok()?;
	fetch(&dst, Some(ar.checksum_url()))
		.and_then(|chk|
			if let Ok(v) = ar.parse_checksums(&chk) { Some(v) }
			else {
				if ! quiet {
					log!(@trace [chk] "Failed to parse AccurateRip reference checksums.");
				}
				None
			}
		)
		.and_then(|mut chk| {
			let idx = usize::from(track.number() - 1);
			if idx < chk.len() { Some(chk.remove(idx)) }
			else {
				if ! quiet {
					log!(@trace [chk] "AccurateRip checksums do not contain track {idx}.");
				}
				None
			}
		})
}

#[must_use]
/// # Fetch/Parse CTDB Checksums.
fn fetch_ctdb_checksums(
	toc: &Toc,
	track: Track,
	quiet: bool,
) -> Option<CtdbTrackChecksums> {
	let dst = ctdb_lookup_path(toc).ok()?;
	fetch(&dst, Some(toc.ctdb_checksum_url()))
		.and_then(|chk| {
			if
				let Ok(chk2) = std::str::from_utf8(&chk) &&
				let Ok(v) = toc.ctdb_parse_checksums(chk2)
			{
				Some(v)
			}
			else {
				if ! quiet {
					log!(@trace [chk] "Unable to parse CUETools reference checksums.");
				}
				None
			}
		})
		.and_then(|mut chk| {
			let idx = usize::from(track.number() - 1);
			if idx < chk.len() { Some(chk.remove(idx)) }
			else {
				if ! quiet {
					log!(@trace [chk] "CUETools checksums do not contain track {idx}.");
				}
				None
			}
		})
}
