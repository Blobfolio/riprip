/*!
# Rip Rip Hooray: Repair (Interleaving, Offsets, and CRC)
*/

use cdtoc::CtdbParityData;
use crate::KillSwitch;
use crc32fast::Hasher;
use std::{
	num::NonZeroU16,
	ops::Range,
};
use super::{
	lookup::Entry,
	rs::{
		Field,
		MAX_PARITY,
	},
};



/// # CTDB Stride in Stereo Frames.
///
/// Ten sectors worth of stereo samples, i.e. `5880`.
const STRIDE: usize = super::STRIDE.get() as usize;

/// # Lanes.
///
/// There are two 16-bit lanes per stereo frame in a row.
const LANES: usize = STRIDE * 2;

/// # Syndromes Length.
///
/// There isn't a huge difference between npar8 and npar16, so we might
/// as well just assume the latter to benefit from the hardcoded length.
const SYNDROMES_LEN: usize = LANES * 16;



#[derive(Debug, Clone, Copy)]
/// # Repair Geometry.
///
/// This struct holds the interval that CTDB covers and its shortened RS
/// dimensions.
///
/// Note: at runtime, STRIDE is always/only 5880; the generic is just for
/// testing.
pub(super) struct Geometry {
	/// # Number of Complete Protected Rows.
	rows: NonZeroU16,
}

impl Geometry {
	#[expect(clippy::cast_possible_truncation, reason = "False positive.")]
	/// # New.
	///
	/// Determine the number of full protected rows in the audio image, given
	/// the stride and total frame count.
	pub(super) const fn new(frames: usize) -> Option<Self> {
		if
			let Some(rows) = (frames / STRIDE).checked_sub(2) &&
			rows + MAX_PARITY <= (u16::MAX as usize) &&
			let Some(rows) = NonZeroU16::new(rows as u16)
		{
			Some(Self { rows })
		}
		else { None }
	}

	#[must_use]
	/// # Rows.
	const fn rows(self) -> NonZeroU16 { self.rows }

	#[must_use]
	/// # Protected Range.
	///
	/// Return the sector range after an offset is applied.
	pub(super) const fn window(self, offset: isize) -> Range<usize> {
		let start = STRIDE.saturating_add_signed(offset);
		start..start + (self.rows().get() as usize) * STRIDE
	}
}



#[derive(Debug, Clone, Copy, Eq, PartialEq)]
/// # Sample Quality.
///
/// Classifies the quality of a stereo frame in a recovery snapshot.
pub(super) enum Quality {
	/// # Trusted.
	///
	/// Independently verified by the existing per-track verifier.
	Trusted,

	/// # Likely.
	///
	/// Repeated physical reads agreed.
	Likely,

	/// # Weak.
	///
	/// A physical candidate exists, but lacks a qualifying majority.
	Weak,

	/// # Erasure.
	///
	/// The drive reported C2, or a frame could not be read.
	Erasure,
}



#[derive(Debug, Clone, Eq, PartialEq)]
/// # Repair Details.
///
/// This struct holds a CRC-verified set of XOR corrections in original,
/// drive-corrected coordinates.
pub(super) struct Repair {
	/// # Pressing Alignment (Stereo Frames).
	offset: isize,

	/// # Word Positions in the Local Audio Image and Their XOR Changes.
	corrections: Vec<(usize, u16)>,
}

impl Repair {
	#[must_use]
	/// # From Offset.
	pub(super) const fn new(offset: isize) -> Self {
		Self { offset, corrections: Vec::new() }
	}

	#[must_use]
	/// # Offset.
	pub(super) const fn offset(&self) -> isize { self.offset }

	#[must_use]
	/// # Corrections.
	pub(super) const fn corrections(&self) -> &[(usize, u16)] {
		self.corrections.as_slice()
	}
}



#[derive(Debug, Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
/// # Repair State Errors.
///
/// This enum is used to qualify the furthest validation reached without
/// obtaining a unique repair.
pub(crate) enum RepairError {
	/// # Repair Disabled.
	///
	/// Repair may or may not be possible; no lookup was performed because
	/// the rip is either incomplete or repair was explicitly disabled.
	Disabled,

	/// # No Qualifying Entries.
	///
	/// The CUETools lookup either returned no parity records or none with
	/// the confidence required.
	NoParity,

	/// # Syndrome Mismatch.
	///
	/// The syndrome fingerprint couldn't be matched at any tested alignment,
	/// either because it doesn't apply to our rip or our rip is too messed up
	/// to proeprly identify.
	Alignment,

	/// # Correction Failed.
	///
	/// Lane corrections couldn't be applied without losing trusted words,
	/// likely indicating the rip is still a little too messed up for repair.
	Codeword,

	/// # Checksum Mismatch.
	///
	/// Post-repair verification failed to match the associated checksums.
	/// Again, the rip quality probably isn't good enough yet for repair.
	Checksum,

	/// # Contradictory Solutions.
	///
	/// Two or more distinct repair candidates were found. Without knowing
	/// which is "right", both are ignored.
	///
	/// TODO: we could either ask the user for input at the end, or add a
	/// CLI tie-breaker preference option (most popular, least changes), or
	/// maybe just for a specific entry ID.
	Ambiguous,

	/// # User Abort.
	///
	/// The killswitch was fired during figuring.
	Canceled,
}



#[derive(Debug)]
/// # Repair State Snapshot.
///
/// The reusable, unshifted syndromes and quality distribution of one snapshot.
pub(super) struct Snapshot<'a> {
	/// # Image Dimensions and Protected Window.
	geometry: Geometry,

	/// # Original PCM.
	///
	/// This is referenced for the checksums and offset scan.
	pcm: &'a [u16],

	/// # Frame Quality.
	///
	/// Evidence per stereo frame, including the excluded edges.
	quality: &'a [Quality],

	/// # Unshifted Syndromes, in Wire Order.
	syndromes: Box<[u16; SYNDROMES_LEN]>,

	/// # Unshifted Quality Hints.
	///
	/// This holds one entry per stereo frame in a row.
	hints: Box<[LaneHints; STRIDE]>,
}

impl<'a> Snapshot<'a> {
	/// # Max Repair Alignment (Absolute).
	///
	/// Parity records are checked for matches at the range of offsets between
	/// ± `MAX_ALIGN`.
	const MAX_ALIGN: isize = STRIDE.cast_signed() - 1;

	#[must_use]
	/// # New Instance.
	///
	/// Evaluate each unshifted lane once, independent of the lookup entries.
	pub(super) fn new(
		geometry: Geometry,
		pcm: &'a [u16],
		quality: &'a [Quality],
		killed: KillSwitch,
	) -> Option<Self> {
		let range = geometry.window(0);
		let samples = &pcm.get(2 * range.start..2 * range.end)?;

		// Sort out the symbols.
		let mut syndromes = vec![0_u16; SYNDROMES_LEN];
		for (root, sums) in syndromes.as_chunks_mut::<LANES>().0.iter_mut().enumerate() {
			if killed.killed() { return None; }

			let [low, high] = Field::multiplier(Field::alpha(root));

			for row in samples.as_chunks::<LANES>().0 {
				for (sum, &symbol) in sums.iter_mut().zip(row) {
					let [lo, hi] = sum.to_le_bytes();
					*sum = low[usize::from(lo)] ^ high[usize::from(hi)] ^ symbol;
				}
			}
		}
		let syndromes: Box<[u16; SYNDROMES_LEN]> = syndromes.try_into().ok()?;

		// Sort out the hints.
		let mut hints = vec![LaneHints::default(); STRIDE];
		for (row, quality) in quality.get(range)?.as_chunks::<STRIDE>().0.iter().enumerate() {
			for (hint, &quality) in hints.iter_mut().zip(quality) {
				hint.remember(row, quality);
			}
		}
		let hints: Box<[LaneHints; STRIDE]> = hints.try_into().ok()?;

		Some(Self { geometry, pcm, quality, syndromes, hints })
	}

	/// # Find Alignment.
	///
	/// Find an alignment whose corrections satisfy the published checksums.
	pub(super) fn find(
		&self,
		entry: &Entry,
		killed: KillSwitch,
	) -> Result<Repair, RepairError> {
		let offsets = std::iter::once(0).chain((1..=Self::MAX_ALIGN).flat_map(|n| [n, -n]));
		let reference = entry.parity_data();
		let mut verified: Option<Repair> = None;
		let mut reason = RepairError::Alignment;
		for offset in offsets {
			if killed.killed() { return Err(RepairError::Canceled); }

			// Any valid alignment has decodable syndromes in these lanes.
			// They span the stride so a shifted or silent first lane does
			// not cause a full decode for every offset.
			let anchors = [0, 1, LANES / 4, LANES / 2, 3 * LANES / 4, LANES - 1];
			if ! anchors.into_iter().all(|lane| {
				self.with_hints(lane / 2, offset, |hint| {
					self.decode_lane(lane, offset, reference, hint, Hints::Known).is_some()
				})
			}) { continue; }

			if reason == RepairError::Alignment { reason = RepairError::Codeword; }
			let window = self.geometry.window(offset);
			for hints in [Hints::Known, Hints::Unknown, Hints::Suspect] {
				let Some(corrections) = self.solve(offset, reference, hints, killed) else { break; };

				// Identical patches give exactly the same local PCM, even
				// when more than one pressing alignment can explain it.
				if verified.as_ref().is_some_and(|repair| repair.corrections == corrections) { break; }

				// Failure after this will be checksum-related.
				reason = RepairError::Checksum;
				if
					checksum(self.pcm, window.clone(), &corrections) == entry.disc_checksum() &&
					matches_tracks(self.pcm, entry, window.clone(), offset, &corrections)
				{
					// No corrections?
					if corrections.is_empty() { return Ok(Repair::new(offset)); }

					// Two verifications?!
					if verified.is_some() { return Err(RepairError::Ambiguous); }

					// Store the result and back around again.
					verified = Some(Repair { offset, corrections });
					break;
				}
			}
		}

		if killed.killed() { Err(RepairError::Canceled) }
		else { verified.ok_or(reason) }
	}

	#[must_use]
	/// # Make Candidate!
	///
	/// Assemble a complete candidate at one alignment.
	fn solve(
		&self,
		offset: isize,
		reference: &CtdbParityData,
		hints: Hints,
		killed: KillSwitch,
	) -> Option<Vec<(usize, u16)>> {
		let start = self.geometry.window(offset).start * 2;
		let mut corrections = Vec::new();
		for frame in 0..STRIDE {
			if killed.killed() { return None; }

			self.with_hints(frame, offset, |hint| {
				for lane in [frame * 2, frame * 2 + 1] {
					let changes = self.decode_lane(lane, offset, reference, hint, hints)?;
					corrections.extend(changes.into_iter().map(|(row, magnitude)| {
						(start + lane + row * LANES, magnitude)
					}));
				}
				Some(())
			})?;
		}
		corrections.sort_unstable_by_key(|&(word, _)| word);
		Some(corrections)
	}

	#[must_use]
	/// # Re-Index w/ Hints.
	///
	/// Re-index a lane at a pressing offset using the unshifted recovery
	/// statistics.
	fn with_hints<T>(
		&self,
		frame: usize,
		offset: isize,
		f: impl FnOnce(&LaneHints) -> T,
	) -> T {
		let shifted = STRIDE.saturating_add_signed(offset) + frame;
		let lane = shifted % STRIDE;
		let hint = &self.hints[lane];
		let rollover = (shifted / STRIDE).cast_signed() - 1;
		if rollover == 0 { return f(hint); }
		let end = usize::from(self.geometry.rows().get()) * STRIDE + lane;
		f(&hint.shifted(
			self.geometry,
			rollover,
			self.quality[lane],
			self.quality[STRIDE + lane],
			self.quality[end],
			self.quality[end + STRIDE]
		))
	}

	#[must_use]
	/// # Decode Lane.
	///
	/// Recover one lane without modifying the underlying samples.
	fn decode_lane(
		&self,
		lane: usize,
		offset: isize,
		reference: &CtdbParityData,
		hint: &LaneHints,
		order: Hints,
	) -> Option<Vec<(usize, u16)>> {
		let roots = SymbolCount::from_parity(reference);
		let window = self.geometry.window(offset);
		let start = window.start * 2 + lane;
		let first_frame = start / 2;

		// Convert the parity to a slice and double-check the length, more as
		// a reminder to the compiler than an indication it might fail.
		let slice = reference.as_slice();
		if slice.len() <= (roots as usize) * LANES + lane {
			std::hint::cold_path();
			return None;
		}

		// Build up the delta.
		let mut delta = [0; MAX_PARITY];
		for (diff, root) in delta[..=roots as usize].iter_mut().zip(SymbolCount::ALL) {
			*diff = self.shifted_syndrome(root, start) ^ slice[(root as usize) * LANES + lane];
		}

		// Sort out the hints.
		let erased = hint.erased.get(..hint.erasures);
		let suspect =
			if hint.suspects == hint.erasures { None }
			else { hint.suspect.get(..hint.suspects) };
		let unknown = Some(&[][..]);
		let orders = match order {
			Hints::Known =>   [erased.filter(|_| hint.erasures != 0), unknown, suspect],
			Hints::Unknown => [unknown, erased.filter(|_| hint.erasures != 0), suspect],
			Hints::Suspect => [suspect, erased.filter(|_| hint.erasures != 0), unknown],
		};

		// Decode.
		orders.into_iter().flatten().find_map(|rows| {
			Field::decode(&delta[..=roots as usize], self.geometry.rows(), rows)
				.filter(|patch| patch.iter().all(|&(row, _)| {
					self.quality[first_frame + row * STRIDE] != Quality::Trusted
				}))
		})
	}

	#[inline]
	#[must_use]
	/// # Shfit Syndrome.
	///
	/// Evaluate the shifted lane by dropping and adding its edge terms.
	const fn shifted_syndrome(&self, root: SymbolCount, start: usize) -> u16 {
		let root = root as usize;
		let lane = start % LANES;
		let base = self.syndromes[root * LANES + lane];
		let last = (self.geometry.rows().get() as usize) * LANES + lane;
		let leading_power = root * ((self.geometry.rows().get() as usize) - 1);
		if start < LANES {
			Field::mul_alpha(base ^ self.pcm[last], 65_535 - root) ^
			Field::mul_alpha(self.pcm[lane], leading_power)
		}
		else if start >= 2 * LANES {
			Field::mul_alpha(
				base ^ Field::mul_alpha(self.pcm[LANES + lane], leading_power),
				root,
			) ^
			self.pcm[last + LANES]
		}
		else { base }
	}
}



#[derive(Debug, Clone, Copy, Eq, PartialEq)]
/// # Ordering Hints.
///
/// Ordering for credible location hints when a lane has several decodes.
enum Hints {
	/// # Prefer C2 and Unread Positions.
	Known,

	/// # Prefer Correcting w/o Erasures.
	///
	/// Used in case C2 overreported.
	Unknown,

	/// # Prefer Treating All Low-Quality Positions as Located Erasures.
	Suspect,
}



#[derive(Debug, Default, Clone, Copy)]
/// # Lane Hints.
///
/// A codeword's known erasures and all uncertain positions, capped for
/// decoding.
struct LaneHints {
	/// # Leading Known-Erasure Rows (Up to the Decoding Budget).
	erased: [usize; Self::LEN],

	/// # Leading Suspect Rows, Including Possible Erasures.
	suspect: [usize; Self::LEN],

	/// # Total Known-Erasure Count, Including Suspects.
	erasures: usize,

	/// # Total Suspect Count, Including Erasures.
	suspects: usize,
}

impl LaneHints {
	/// # Hint Data Size.
	const LEN: usize = MAX_PARITY + 2;

	/// # Add Evidence.
	///
	/// Add evidence from one row without growing the decoding arrays.
	const fn remember(&mut self, row: usize, quality: Quality) {
		if matches!(quality, Quality::Weak | Quality::Erasure) {
			if matches!(quality, Quality::Erasure) {
				if self.erasures < Self::LEN { self.erased[self.erasures] = row; }
				self.erasures += 1;
			}

			if self.suspects < Self::LEN { self.suspect[self.suspects] = row; }
			self.suspects += 1;
		}
	}

	#[must_use]
	/// # Shift Row.
	///
	/// Return a copy of the lane hints with the edge row into or out of a
	/// shifted lane replaced.
	const fn shifted(
		&self,
		geometry: Geometry,
		rollover: isize,
		before: Quality,
		first: Quality,
		last: Quality,
		after: Quality,
	) -> Self {
		/// # Map Hints.
		///
		/// A sub-stride offset preserves each lane's order and can replace
		/// at most its first or last element.
		///
		/// This method returns a new set and count, shifted accordingly.
		const fn map(
			geometry: Geometry,
			rollover: isize,
			rows: &[usize; LaneHints::LEN],
			count: usize,
			drop: bool,
			add: bool,
		) -> ([usize; LaneHints::LEN], usize) {
			let mut out = [0_usize; LaneHints::LEN];

			let mut len = (add && rollover < 0) as usize;
			let mut i = 0;
			while i < LaneHints::LEN && i < count {
				if
					let Some(row) = rows[i].checked_add_signed(-rollover) &&
					row < (geometry.rows().get() as usize) &&
					len < LaneHints::LEN
				{
					out[len] = row;
					len += 1;
				}
				i += 1;
			}

			if add && rollover > 0 && len < LaneHints::LEN {
				out[len] = (geometry.rows().get() as usize) - 1;
			}

			(out, count - (drop as usize) + (add as usize))
		}

		const {
			assert!(1 <= STRIDE && STRIDE <= 5880, "BUG: STRIDE must be 1..=5880.");
		}

		let (drop, add) = if rollover > 0 { (first, after) } else { (last, before) };
		let (erased, erasures) = map(
			geometry,
			rollover,
			&self.erased,
			self.erasures,
			matches!(drop, Quality::Erasure),
			matches!(add, Quality::Erasure),
		);
		let (suspect, suspects) = map(
			geometry,
			rollover,
			&self.suspect,
			self.suspects,
			matches!(drop, Quality::Weak | Quality::Erasure),
			matches!(add, Quality::Weak | Quality::Erasure),
		);
		Self { erased, suspect, erasures, suspects }
	}
}



/// # Helper: Symbol Counts.
macro_rules! symbols {
	( $( $k:ident $v:literal, )+ ) => (
		#[repr(u8)]
		#[derive(Debug, Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
		/// # Symbol Count.
		///
		/// This enum covers the possible parity symbol counts, `1..=16`, with
		/// literals downshifted by one to satisfy [N; 16]-sized arrays.
		///
		/// This just helps the compiler eliminate some bounds checks.
		enum SymbolCount {
			$(
				#[doc = concat!("# `", stringify!($v), "`.")]
				$k = $v,
			)+
		}

		impl SymbolCount {
			/// # ALL Symbols.
			const ALL: [Self; MAX_PARITY] = [ $( Self::$k, )+ ];

			#[must_use]
			/// # From Parity Data.
			const fn from_parity(data: &CtdbParityData) -> Self {
				match data {
					CtdbParityData::Npar8(_) => Self::Num08,
					CtdbParityData::Npar16(_) => Self::Num16,
				}
			}
		}
	);
}

/// # Sanity Checks.
const _: () = {
	let mut all = SymbolCount::ALL.as_slice();
	while let [next, rest @ ..] = all {
		assert!(
			(rest.is_empty() && (*next as usize) + 1 == MAX_PARITY) ||
			((*next as u8) + 1 == rest[0] as u8),
			"BUG: symbol counts are not sequential.",
		);
		all = rest;
	}
};

symbols! {
	Num01  0,
	Num02  1,
	Num03  2,
	Num04  3,
	Num05  4,
	Num06  5,
	Num07  6,
	Num08  7,
	Num09  8,
	Num10  9,
	Num11 10,
	Num12 11,
	Num13 12,
	Num14 13,
	Num15 14,
	Num16 15,
}



#[must_use]
/// # CRC with Corrections.
///
/// Stream a checksummed interval with the proposed corrections applied,
/// returning the resulting CRC32 checksum.
fn checksum(pcm: &[u16], range: Range<usize>, corrections: &[(usize, u16)])
-> u32 {
	let first = range.start * 2;
	let end = range.end * 2;
	let Some(slice) = pcm.get(first..end) else {
		// This shouldn't ever fail.
		std::hint::cold_path();
		return 0;
	};

	let mut crc = Hasher::new();
	let mut buffer = [0_u8; 8192];
	let mut changes = corrections[corrections.partition_point(|&(word, _)| word < first)..]
		.iter()
		.peekable();
	for (block, symbols) in slice.chunks(buffer.len() / 2).enumerate() {
		let start = first + block * (buffer.len() / 2);
		for (i, (&symbol, bytes)) in symbols.iter().zip(buffer.as_chunks_mut::<2>().0).enumerate() {
			let mut symbol = symbol;
			if let Some(next) = changes.next_if(|&&(word, _)| word == start + i) {
				symbol ^= next.1;
			}
			*bytes = symbol.to_le_bytes();
		}
		crc.update(&buffer[..symbols.len() * 2]);
	}
	crc.finalize()
}

#[must_use]
/// # Matches Tracks?
///
/// Check every published track CRC in the pressing's track coordinates.
fn matches_tracks(
	pcm: &[u16],
	entry: &Entry,
	window: Range<usize>,
	offset: isize,
	corrections: &[(usize, u16)],
) -> bool {
	entry.checks().iter().all(|(track, expected)| {
		let start =
			if track.start == 0 { window.start }
			else if let Some(start) = track.start.checked_add_signed(offset) { start }
			else { return false; };

		let end =
			if track.end == pcm.len() / 2 { window.end }
			else if let Some(end) = track.end.checked_add_signed(offset) { end }
			else { return false; };

		start < end &&
		end <= pcm.len() / 2 &&
		checksum(pcm, start..end, corrections) == *expected
	})
}



#[cfg(test)]
mod tests {
	use crate::{
		FRAMES_PER_SECOND,
		KillSwitch,
		RepairError,
		rip::ctdb::Entry,
		SAMPLES_PER_SECTOR,
	};
	use std::sync::{
		Arc,
		atomic::AtomicBool,
		LazyLock,
	};
	use super::{
		CtdbParityData,
		Geometry,
		LANES,
		Quality,
		Snapshot,
		STRIDE,
	};

	/// # Pseudo Killswitch Bool.
	static ACTIVE: LazyLock<Arc<AtomicBool>> = LazyLock::new(|| Arc::new(AtomicBool::new(false)));

	/// # Samples Per Sector.
	const SECTOR: usize = SAMPLES_PER_SECTOR as usize;

	/// # Two Seconds of Frames.
	const FRAMES: usize = 2_usize * FRAMES_PER_SECOND as usize * SECTOR;

	/// # Field Product.
	///
	/// Multiply in the polynomial basis, independently of the decoder's
	/// tables.
	fn field_product(a: u16, b: u16) -> u16 {
		let mut bits = u32::from(a);
		let mut product = 0;
		for i in 0..16 {
			if b & (1 << i) != 0 { product ^= bits; }
			bits <<= 1;
			if bits & 0x1_0000 != 0 { bits ^= 0x1_100b; }
		}
		u16::try_from(product).expect("reduced field element")
	}

	/// # Fixture.
	///
	/// Generate "audio" samples given the frame count.
	fn fixture(frames: usize) -> Vec<u16> {
		let mut rng = 0x6158_47f0_u32;
		(0..frames * 2).map(|_| {
			rng ^= rng << 13;
			rng ^= rng >> 17;
			rng ^= rng << 5;
			u16::from_le_bytes([rng.to_le_bytes()[0], rng.to_le_bytes()[1]])
		}).collect()
	}

	/// # Get Kill Switch.
	fn kill_switch() -> KillSwitch { KillSwitch::from(&*ACTIVE) }

	/// # Reference Syndrome.
	///
	/// Build wire-order syndromes by summing columns of the parity check matrix.
	fn reference<const PARITY_LEN: usize>(
		pcm: &[u16],
		geometry: Geometry,
		offset: isize,
	) -> Box<[u16; PARITY_LEN]> {
		const {
			assert!(
				PARITY_LEN != 0 &&
				PARITY_LEN.is_multiple_of(STRIDE * 2),
				"BUG: PARITY_LEN must be multiple of LANES."
			);
		}

		let first = 2 * geometry.window(offset).start;
		let mut out = vec![0; PARITY_LEN];
		let mut root = 1;
		for row in out.chunks_exact_mut(STRIDE * 2) {
			let mut weight = 1;
			for at in (0..usize::from(geometry.rows().get())).rev() {
				let start = first + at * STRIDE * 2;
				for (s, &word) in row.iter_mut().zip(&pcm[start..start + STRIDE * 2]) {
					*s ^= field_product(word, weight);
				}
				assert_ne!(weight, 0, "weight cannot be zero");
				weight = field_product(weight, root);
			}
			root = field_product(root, 2);
		}
		out.try_into().unwrap()
	}

	#[test]
	/// # Test Repair.
	///
	/// Generate an audio sample and parity data, then mess it up a bit to
	/// confirm resurrection works at various offsets.
	fn t_repair() {
		// Simulate two tracks.
		const SPLIT: usize = FRAMES / 2;

		// Generate some audio and parity.
		let geometry = Geometry::new(FRAMES).unwrap();
		let audio = fixture(FRAMES);

		// Test corrections with negative, positive, and no offsets.
		for offset in [0, -173, 191] {
			// Mock up some damage.
			let mut damaged = audio.clone();
			let mut flags = vec![Quality::Likely; FRAMES];
			let wrap = geometry.window(offset).start + 6 * STRIDE;
			for frame in wrap - SECTOR / 2..wrap + SECTOR / 2 {
				damaged[2 * frame] ^= 0x430b;
				damaged[2 * frame + 1] ^= 0x9593;
				flags[frame] = Quality::Erasure;
			}
			for frame in SPLIT - 93..SPLIT + 61 {
				damaged[2 * frame + 1] ^= 0xffff;
				flags[frame] = Quality::Weak;
			}
			damaged[2 * (SPLIT + 127)] ^= 0x080d;

			// Check the damage. Haha.
			assert_ne!(audio, damaged);

			// Generate two different parity datasets with different symbol
			// counts.
			let parity8 = CtdbParityData::Npar8(reference::<{LANES * 8}>(&audio, geometry, offset));
			let parity16 = CtdbParityData::Npar16(reference::<{LANES * 16}>(&audio, geometry, offset));

			// Mock up an entry with the first parity data and snapshot.
			let entry = Entry::test_record(&audio, geometry, parity8, offset, SPLIT);
			let Some(snapshot) = Snapshot::new(
				geometry,
				&damaged,
				&flags,
				kill_switch(),
			) else {
				panic!("Snapshot::new at offset {offset:+}, npar 8 failed");
			};

			// Calculate repairs.
			let Ok(repair) = snapshot.find(&entry, kill_switch()) else {
				panic!("Snapshot::find at offset {offset:+}, npar 8 failed");
			};

			// Repair offset should match.
			assert_eq!(repair.offset(), offset);

			// Apply corrections.
			let mut fixed = damaged.clone();
			for (word, delta) in repair.corrections().iter().copied() {
				fixed[word] ^= delta;
			}

			// They should now match!
			assert_eq!(audio, fixed);

			// Repeat for npar16.
			let entry = Entry::test_record(&audio, geometry, parity16, offset, SPLIT);
			let Some(snapshot) = Snapshot::new(
				geometry,
				&damaged,
				&flags,
				kill_switch(),
			) else {
				panic!("Snapshot::new at offset {offset:+}, npar 8 failed");
			};

			// Calculate repairs.
			let Ok(repair) = snapshot.find(&entry, kill_switch()) else {
				panic!("Snapshot::find at offset {offset:+}, npar 8 failed");
			};

			// Repair offset should match.
			assert_eq!(repair.offset(), offset);

			// Apply corrections.
			let mut fixed = damaged.clone();
			for (word, delta) in repair.corrections().iter().copied() {
				fixed[word] ^= delta;
			}

			// They should now match!
			assert_eq!(audio, fixed);
		}
	}

	#[test]
	fn t_repair_checksum_quality_controls() {
		// Simulate two tracks.
		const SPLIT: usize = FRAMES / 2;

		// Generate some audio and parity.
		let geometry = Geometry::new(FRAMES).unwrap();
		let audio = fixture(FRAMES);
		let parity = CtdbParityData::Npar8(reference::<{LANES * 8}>(&audio, geometry, 0));

		// Mock up some damage.
		let mut damaged = audio.clone();
		let wrap = geometry.window(0).start + 6 * STRIDE;
		let covered = wrap - SECTOR / 2;
		damaged[2 * covered]     ^= 1; // Covered.
		damaged[1] ^= 0x2a; // Uncovered.

		let mut flags = vec![Quality::Likely; FRAMES];
		flags[0] = Quality::Erasure;
		flags[covered] = Quality::Trusted;

		let mut entry = Entry::test_record(&audio, geometry, parity, 0, SPLIT);
		let snapshot = Snapshot::new(
			geometry,
			&damaged,
			&flags,
			kill_switch(),
		).unwrap();

		// The "trusted" quality flag should prevent a match.
		assert_eq!(
			snapshot.find(&entry, kill_switch()),
			Err(RepairError::Codeword),
		);

		// Change it to "erasure", though, and it should work.
		flags[covered] = Quality::Erasure;
		let snapshot = Snapshot::new(
			geometry,
			&damaged,
			&flags,
			kill_switch(),
		).unwrap();
		let Ok(repair) = snapshot.find(&entry, kill_switch()) else {
			panic!("Snapshot::find with erasure failed");
		};
		assert_eq!(repair.offset(), 0);

		// Corrections should only help the covered failure, though.
		assert_eq!(repair.corrections(), &[(covered * 2, 1)]);

		// Messing with the disc checksum should cause a new error.
		let before = entry.disc_checksum();
		entry.disc_checksum ^= 1;
		assert_eq!(
			snapshot.find(&entry, kill_switch()),
			Err(RepairError::Checksum),
		);

		// Change it back.
		entry.disc_checksum = before;
		assert_eq!(repair.corrections(), &[(covered * 2, 1)]);

		// Same with the track.
		entry.checks[0].1 ^= 1;
		assert_eq!(
			snapshot.find(&entry, kill_switch()),
			Err(RepairError::Checksum),
		);
	}

	#[test]
	fn t_repair_ambiguous() {
		// Pair length.
		const PAIRS: usize = FRAMES / 2;

		// Simulate two tracks.
		const SPLIT: usize = PAIRS / 2;

		// Generate some audio and parity.
		let geometry = Geometry::new(PAIRS).unwrap();
		let mut audio = vec![0; FRAMES];
		audio[PAIRS + 2] = 0x7e55;
		audio[PAIRS + 3] = 0x7e55;
		let parity = CtdbParityData::Npar16(reference::<{LANES * 16}>(&audio, geometry, 0));

		// Mock up an entry and calculate repair.
		let entry = Entry::test_record(&audio, geometry, parity, 0, SPLIT);
		let snapshot = Snapshot::new(
			geometry,
			&[0; FRAMES],
			&[Quality::Likely; PAIRS],
			kill_switch(),
		).unwrap();

		// Should be too ambiguous.
		assert_eq!(
			snapshot.find(&entry, kill_switch()),
			Err(RepairError::Ambiguous),
		);
	}

	#[test]
	fn t_repair_with_faulty_erasure_hints() {
		// Generate some audio and parity.
		let geometry = Geometry::new(FRAMES).unwrap();
		let audio = fixture(FRAMES);
		let parity = CtdbParityData::Npar8(reference::<{ LANES * 8 }>(&audio, geometry, 0));
		let entry = Entry::test_record(&audio, geometry, parity, 0, FRAMES / 2);

		// Mock up some damage.
		let mut damaged = audio.clone();
		let mut flags = vec![Quality::Likely; FRAMES];

		// A multiple of the generator has zero syndrome. Splitting its five
		// consecutive nonzero coefficients between genuine errors and another
		// plausible patch makes two syndrome-valid decodes.
		let mut generator = [1, 0, 0, 0, 0];
		let mut root = 1;
		for degree in 1..=4 {
			for i in (1..=degree).rev() {
				generator[i] ^= field_product(generator[i - 1], root);
			}
			root = field_product(root, 2);
		}

		let lane_frame = |row: usize| geometry.window(0).start + (3 + row) * STRIDE + 9;
		damaged[lane_frame(0) * 2] ^= generator[0];
		damaged[lane_frame(1) * 2] ^= generator[1];
		flags[lane_frame(2)] = Quality::Erasure;
		flags[lane_frame(3)] = Quality::Erasure;

		// Calculate corrections.
		let snapshot = Snapshot::new(
			geometry,
			&damaged,
			&flags,
			kill_switch(),
		).unwrap();
		let repair = snapshot.find(&entry, kill_switch()).unwrap();

		// Applying them should restore the data.
		for (at, delta) in repair.corrections().iter().copied() {
			damaged[at] ^= delta;
		}
		assert_eq!(damaged, audio);
	}

	#[test]
	fn t_repair_capacity() {
		// This test requires a longer sample than the others.
		const FRAMES: usize = 10_usize * FRAMES_PER_SECOND as usize * SECTOR;

		// Generate some audio and parity.
		let geometry = Geometry::new(FRAMES).unwrap();
		let audio = fixture(FRAMES);
		let parity = CtdbParityData::Npar16(reference::<{LANES * 16}>(&audio, geometry, 0));
		let entry = Entry::test_record(&audio, geometry, parity, 0, FRAMES / 2);

		let start = geometry.window(0).start;
		for (errors, erasures, should_repair) in [
			(1, 0, true),  (8,  0, true),  (0, 16, true),
			(4, 8, true),  (7,  2, true),  (2, 12, true),
			(9, 0, false), (0, 17, false), (5,  7, false),
		] {
			// Mock up some damage accordingly.
			let mut damaged = audio.clone();
			let mut flags = vec![Quality::Likely; FRAMES];
			for i in 0..(errors + erasures) {
				let frame = start + (i * 3 + 1) * STRIDE + 2;
				damaged[frame * 2] ^= 0xb351;
				if i < erasures { flags[frame] = Quality::Erasure; }
			}

			let snapshot = Snapshot::new(
				geometry,
				&damaged,
				&flags,
				kill_switch(),
			).unwrap();

			// Calculate corrections.
			match snapshot.find(&entry, kill_switch()) {
				Ok(repair) => {
					// We should have expected this.
					assert!(
						should_repair,
						"Unexpected repair with {errors} errors and {erasures} erasures.",
					);

					// Apply the corrections to confirm they did the trick.
					for (word, delta) in repair.corrections().iter().copied() {
						damaged[word] ^= delta;
					}
					assert_eq!(damaged, audio);
				},
				Err(_) => assert!(
					! should_repair,
					"Expected repair with {errors} errors and {erasures} erasures.",
				),
			}
		}
	}
}
