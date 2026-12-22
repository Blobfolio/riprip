/*!
# Rip Rip Hooray: Rip Data.
*/

use cdtoc::{
	Toc,
	TocKind,
	Track,
};
use crate::{
	BYTES_PER_SAMPLE,
	CacheWriter,
	macros::log,
	ReadOffset,
	RipOptions,
	RipRipError,
	RipSample,
	Sample,
	SAMPLE_OVERREAD,
	SAMPLES_PER_SECTOR,
	state_path,
	track_path,
};
use std::{
	fs::File,
	io::{
		BufReader,
		BufWriter,
	},
	path::{
		Path,
		PathBuf,
	},
	range::legacy::Range,
};
use super::{
	ctdb::RepairResult,
	OffsetRipIter,
	sample::RipSector,
	TrackQuality,
};



/// # Sample Replacements.
pub(super) type RepairedSamples = Box<[(usize, RipSample, Sample)]>;

/// # Buffer Size.
///
/// The buffer size to use for `BufReader`/`BufWriter` instances.
const BUFFER_SIZE: usize = 16 * 1024;

/// # Magic Bytes.
///
/// This is used to identify `RipState` files, as well as the format "version"
/// used at the time of their construction, making sure we don't waste time
/// trying to shove bytes into the wrong format.
const MAGIC: [u8; 8] = *b"RRip0004";

/// # Wave Header.
///
/// Every header is the same, except for two four-byte blocks specifying the
/// file and data sizes.
pub(super) const WAVE_HEADER: [u8; 44] = [
	82, 73, 70, 70,    // "RIFF"
	0, 0, 0, 0,        // Total file size, minus RIFF and these four bytes
	87, 65, 86, 69,    // "WAVE"
	102, 109, 116, 32, // "fmt "
	16, 0, 0, 0,       // 16: length of the "fmt" chunk data to follow.
	1, 0,              // 1: PCM format.
	2, 0,              // 2: Number of channels.
	68, 172, 0, 0,     // 44,100: Sample rate.
	16, 177, 2, 0,     // 176,400: Sample rate * bps * channels / 8.
	4, 0,              // 4: bps * channels / 8.
	16, 0,             // 16: Bits per sample.
	100, 97, 116, 97,  // "data"
	0, 0, 0, 0,        // Length of the "data" chunk data to follow.
];



#[derive(Debug, Clone, Eq, PartialEq)]
/// # The State Data.
///
/// Because optical drives cannot be trusted to accurately account for the data
/// they return, we need to keep track of all uncertain data given us. With the
/// extra context, we can (hopefully) determine which sample is most likely for
/// each position.
///
/// (Known bad samples and samples confirmed via AccurateRip or CTDB don't
/// require multiple copies. Bad ones will get replaced by better data if it
/// arrives, while confirmed ones are good forever.)
///
/// The data — the rip range — is padded by 10 sectors on either side of the
/// track to account for possible drive read offsets. Depending on the offset,
/// some of that padding might not be written to, but the track itself will
/// always be covered.
///
/// This structure gets saved to disk _en masse_ in a zstd-compressed binary
/// format after each rip pass so operations can be resumed at a later date.
pub(crate) struct RipState {
	/// # Table of Contents.
	toc: Toc,

	/// # Track Number.
	track: Track,

	/// # Disc Range.
	disc_rng: Range<i32>,

	/// # Rip Range.
	rip_rng: Range<i32>,

	/// # Sample Data.
	data: Vec<RipSample>,

	/// # New Rip?
	new: bool,
}

impl RipState {
	/// # New.
	///
	/// Begin or resume a state file for the given track, returning a new
	/// instance.
	///
	/// This method also tests out all of the different integer type
	/// conversions we'll need to use so that elsewhere we can safely
	/// lazy-cast.
	///
	/// ## Errors
	///
	/// This will return an error if the numbers can't fit in the necessary
	/// integer types, the cache is invalid, or the cache is corrupt and the
	/// user opts not to start over.
	pub(crate) fn new(toc: &Toc, track: Track, opts: &RipOptions)
	-> Result<Self, RipRipError> {
		let disc_rng = accessible_range(toc, opts.offset())
			.ok_or(RipRipError::RipOverflow)?;
		let mut out = Self {
			toc: toc.clone(),
			track,
			disc_rng,
			rip_rng: 0..0,
			data: Vec::new(),
			new: true,
		};
		out.init(track, opts)?;
		Ok(out)
	}

	/// # From Repaired Wave.
	///
	/// Load the state, replacing its samples with those from an allegedly
	/// repaired wave export.
	pub(super) fn from_repair(
		toc: &Toc,
		track: Track,
		opts: &RipOptions,
		outcome: &RepairResult,
	) -> Option<(Self, RepairedSamples)> {
		if ! outcome.repaired(track) { return None; }
		let src = outcome.track_path(track)?;

		let mut state = Self::new(toc, track, &opts.preserve_data()).ok()?;

		// Read the temporary wave export. (No need to parse the header; we
		// wrote this file ourselves just a moment ago and will only end up
		// keeping the result if the checksum checks out.)
		let wav = std::fs::read(&src).ok()?;
		let (wav_slice, rem) = wav.get(WAVE_HEADER.len()..)?.as_chunks::<{BYTES_PER_SAMPLE as usize}>();
		if ! rem.is_empty() { return None; }

		// Tease out the corresponding slice in state.
		let rng = state.inner_index_track_rng();
		let state_slice = state.data.get_mut(rng)?;
		if state_slice.len() != wav_slice.len() { return None; }

		// Replace the samples.
		let mut replaced = Vec::with_capacity(256);
		for (k, (old, new)) in state_slice.iter_mut().zip(wav_slice).enumerate() {
			if let Some(dropped) = old.update_repair(*new) {
				replaced.push((k, dropped, *new));
			}
		}

		// Return it if we changed anything.
		if replaced.is_empty() { None }
		else { Some((state, replaced.into_boxed_slice())) }
	}

	#[must_use]
	/// # Exists?
	///
	/// Returns `true` if the state file exists.
	///
	/// Note this does not actually check whether or not the state is _valid_.
	pub(crate) fn exists(toc: &Toc, track: Track) -> bool {
		state_path(toc, track).is_ok_and(|path| path.is_file())
	}

	/// # Replace (Track).
	///
	/// Same as `RipState::new`, but re-use the existing instance's allocations
	/// to reduce the memory overhead. If the track is the same as the one
	/// already represented, it is left alone.
	///
	/// ## Errors
	///
	/// This will return an error if the numbers can't fit in the necessary
	/// integer types, the cache is invalid, or the cache is corrupt and the
	/// user opts not to start over.
	pub(crate) fn replace(&mut self, track: Track, opts: &RipOptions)
	-> Result<(), RipRipError> {
		if self.track == track { Ok(()) }
		else { self.init(track, opts) }
	}

	/// # Initialize.
	///
	/// This does all the actual work for `RipState::new` and `RipState::replace`.
	///
	/// ## Errors
	///
	/// This will return an error if the numbers can't fit in the necessary
	/// integer types, the cache is invalid, or the cache is corrupt and the
	/// user opts not to start over.
	fn init(&mut self, track: Track, opts: &RipOptions) -> Result<(), RipRipError> {
		use std::io::Read;

		// Assume this is new until we learn differently.
		self.new = true;
		self.track = track;
		self.rip_rng = track_rng_to_rip_range(track).ok_or(RipRipError::RipOverflow)?;

		// Let's test the rip range as bytes in various integer sizes to make
		// sure we can freely cast last on.
		(self.rip_rng.end - self.rip_rng.start).checked_mul(i32::from(BYTES_PER_SAMPLE))
			.and_then(|n| u32::try_from(n).ok())   // For wave.
			.and_then(|n| usize::try_from(n).ok()) // For indexing.
			.and_then(|n| isize::try_from(n).ok()) // For vector capacity.
			.ok_or(RipRipError::RipOverflow)?;

		// Reset the data.
		self.data.clear();
		let len = self.rip_rng.len();
		self.data.try_reserve_exact(len).map_err(|_| RipRipError::RipOverflow)?;

		// Load it from a previous session?
		if opts.resume() {
			let idx = track.number();
			let src = state_path(&self.toc, track)?;
			if let Ok(file) = File::open(src) {
				let mut file = BufReader::with_capacity(BUFFER_SIZE, file);

				// Magic header.
				let mut buf = [0_u8; MAGIC.len()];
				if file.read_exact(&mut buf).is_err() || buf != MAGIC {
					// Version change?
					if matches!(buf, [b'R', b'R', b'i', b'p', b'0'..=b'9', b'0'..=b'9', b'0'..=b'9', b'0'..=b'9']) {
						return Err(RipRipError::StateVersion(idx));
					}

					return Err(RipRipError::StateCorrupt(idx));
				}

				// We'll check this after the data is read.
				let mut buf = [0_u8; 4];
				file.read_exact(&mut buf)
					.map_err(|_| RipRipError::StateCorrupt(idx))?;
				let hash = u32::from_le_bytes(buf);

				// Load the data.
				let mut sector = RipSector::new();
				for _ in (0..len).step_by(usize::from(SAMPLES_PER_SECTOR)) {
					let iter = sector.deserialize_from(&mut file)
						.ok_or(RipRipError::StateCorrupt(idx))?;
					self.data.extend(iter);
				}

				// Check the hash now to verify the toc, track, data are
				// (reasonably) what we expected.
				if hash != self.quick_hash() {
					return Err(RipRipError::StateCorrupt(idx));
				}

				// This isn't new, obviously.
				self.new = false;

				// Reset the data?
				if opts.reset() && self.reset() { self.save_state()?; }

				// We're good!
				return Ok(());
			}
		}

		// Prepopulate the data.
		for v in self.rip_rng.clone() {
			if self.disc_rng.contains(&v) { self.data.push(RipSample::Tbd); }
			else { self.data.push(RipSample::Lead); }
		}

		// Done!
		Ok(())
	}
}

impl RipState {
	/// # Reset Counts.
	///
	/// Drop all maybe counts to one so their sectors can be reread. Returns
	/// `true` if anything winds up getting changed.
	fn reset(&mut self) -> bool {
		let before = self.quick_hash();
		for v in &mut self.data {
			if let RipSample::Maybe(v) = v { v.reset(); }
		}
		before != self.quick_hash()
	}

	/// # Save State (Repair).
	///
	/// Same as `RipState::save_state`, except the previous state file is
	/// backed up instead of being overwritten outright.
	pub(crate) fn save_repair_state(&self) -> Result<(), RipRipError> {
		// The regular state path.
		let src = state_path(&self.toc, self.track)
			.map_err(|_| RipRipError::StateSave(self.track.number()))?;

		// The destination we'll be copying to.
		let dst = src.with_added_extension(format!(
			"pre-repair-{}",
			utc2k::unixtime(),
		));

		// In practice this should always be a file!
		if src.is_file() {
			std::fs::copy(&src, &dst)
				.map_err(|_| RipRipError::StateSave(self.track.number()))?;
		}

		let res = self.save_state();

		// If for some reason we couldn't replace the state, try to remove
		// the backup.
		if res.is_err() && dst.is_file() {
			let _res = std::fs::remove_file(&dst);
		}

		res
	}

	/// # Save State.
	///
	/// Save a copy of the state to disk so the rip can be resumed at some
	/// future date.
	///
	/// To help mitigate the storage requirements, the serialized data is
	/// compressed with default-level zstd.
	///
	/// ## Errors
	///
	/// This will bubble up any errors encountered along the way.
	pub(crate) fn save_state(&self) -> Result<(), RipRipError> {
		use std::io::Write;

		// The destination path.
		let dst = state_path(&self.toc, self.track)
			.map_err(|_| RipRipError::StateSave(self.track.number()))?;

		// Serialize -> compress -> write to tmpfile.
		let mut writer = CacheWriter::new(&dst)?;
		{
			let mut buf = BufWriter::with_capacity(BUFFER_SIZE, writer.writer());
			let idx = self.track.number();
			log!(@debug "Saving state data for track {idx} to disk.");

			// The first twelve bytes are reserved for some magic header bits
			// and a CRC32 hash of the toc, track, and data.
			buf.write_all(MAGIC.as_slice())
				.and_then(|()| buf.write_all(self.quick_hash().to_le_bytes().as_slice()))
				.map_err(|_| RipRipError::StateSave(idx))?;

			// Everything else is the sample data…
			let mut sector = RipSector::new();
			for v in self.data.chunks_exact(usize::from(SAMPLES_PER_SECTOR)) {
				sector.serialize_into(v, &mut buf).ok_or(RipRipError::StateSave(idx))?;
			}
		}

		// Save the tmpfile to dst.
		writer.finish()
	}

	/// # Save Track.
	///
	/// Write the best-available copy of the track to WAV format, and return
	/// the path for reference.
	///
	/// ## Errors
	///
	/// This will bubble up any I/O-related errors encountered, but should be
	/// fine.
	pub(crate) fn save_track(&self) -> Result<PathBuf, RipRipError> {
		let dst = track_path(&self.toc, self.track)?;
		let data = self.track_slice();
		log!(@debug "Saving track {} to disk.", self.track.number());
		write_wave(&dst, data.iter().map(RipSample::as_array))?;
		Ok(dst)
	}
}

impl RipState {
	/// # Inner Track Range.
	///
	/// Return the range of `self.data` representing the actual track, i.e.
	/// minus the padding samples.
	fn inner_index_track_rng(&self) -> Range<usize> {
		let start = usize::from(SAMPLE_OVERREAD);
		let end = self.data.len() - usize::from(SAMPLE_OVERREAD);
		start..end
	}
}

impl RipState {
	/// # Offset Rip Iterator.
	///
	/// Return an offset-aware iterator of the sector LSNs to read from, and
	/// the mutable slices to write the responses back to.
	///
	/// ## Errors.
	///
	/// This will return an error if there's a bug in the programming, but that
	/// shouldn't happen. ;)
	pub(super) fn offset_rip_iter(&mut self, opts: &RipOptions)
	-> Result<OffsetRipIter<'_>, RipRipError> {
		// Let's start with the read parts.
		let sector_range = self.sector_rip_range();
		let mut lsn_start = sector_range.start;
		let mut lsn_end = sector_range.end;
		let offset = opts.offset();
		let sectors_abs = i32::from(offset.sectors_abs());

		// Negative offsets require the data be pushed forward to "start" at
		// the right place, so we can't read the very end.
		if offset.is_negative() { lsn_end -= sectors_abs; }
		// Positive offsets require data be pulled backward instead, so we have
		// to skip the very beginning.
		else { lsn_start += sectors_abs; }

		// Now let's figure out where to slice from. Convert the start to
		// samples, subtract the offset (which may be negative), then subtract
		// the first sample in the full range to get the relative slice index.
		let Ok(idx_start) = usize::try_from(
			lsn_start * i32::from(SAMPLES_PER_SECTOR)
				- i32::from(offset.samples())
				- self.rip_rng.start
		) else {
			std::hint::cold_path();
			return Err(RipRipError::Bug("Invalid OffsetRipIter starting index."));
		};

		// The end is easier; just convert the lsn range to samples and add it
		// to our start.
		let idx_end = idx_start + (lsn_start..lsn_end).len()
			* usize::from(SAMPLES_PER_SECTOR);
		if self.data.len() < idx_end {
			std::hint::cold_path();
			return Err(RipRipError::Bug("Invalid OffsetRipIter ending index."));
		}

		OffsetRipIter::new(
			lsn_start..lsn_end,
			&mut self.data[idx_start..idx_end],
			opts.backwards(),
		)
	}

	/// # Full Rip Slice.
	///
	/// Return a slice of all of the samples gathered, not just the track bits.
	pub(crate) const fn rip_slice(&self) -> &[RipSample] { self.data.as_slice() }

	/// # Sector Rip Range.
	///
	/// Convert the sample rip range to a sector rip range and return it.
	pub(crate) const fn sector_rip_range(&self) -> Range<i32> {
		self.rip_rng.start.wrapping_div(SAMPLES_PER_SECTOR as i32)..
		self.rip_rng.end.wrapping_div(SAMPLES_PER_SECTOR as i32)
	}

	/// # Table of Contents.
	///
	/// Return the Table of Contents.
	pub(crate) const fn toc(&self) -> &Toc { &self.toc }

	/// # Track.
	///
	/// Return a copy of the `Track` object.
	pub(crate) const fn track(&self) -> Track { self.track }

	/// # Track Quality.
	///
	/// Add up the bad, maybe, likely, and confirmed samples within the track
	/// range.
	pub(super) fn track_quality(&self, opts: &RipOptions) -> TrackQuality {
		let slice = self.track_slice();
		TrackQuality::new(slice, opts.rereads())
	}

	#[must_use]
	/// # Repaired Samples.
	///
	/// Return the total number of repaired samples, if any.
	pub(super) fn repaired_samples(&self) -> usize {
		self.track_slice()
			.iter()
			.filter(|v| matches!(v, RipSample::Repair(_)))
			.count()
	}

	/// # Track Slice.
	///
	/// Return a slice of the samples comprising the actual track, i.e. minus
	/// the padding.
	pub(crate) fn track_slice(&self) -> &[RipSample] {
		let rng = self.inner_index_track_rng();
		&self.data[rng]
	}
}

impl RipState {
	/// # Is New?
	///
	/// Returns `true` if the data was not seeded from a previous state.
	pub(crate) const fn is_new(&self) -> bool { self.new }

	/// # Quick Hash.
	///
	/// Hash the contents of the ripped data. This provides an easy metric for
	/// comparison to e.g. determine if anything changed between runs.
	pub(crate) fn quick_hash(&self) -> u32 {
		use std::hash::Hash;
		let mut hasher = crc32fast::Hasher::new();
		self.toc.hash(&mut hasher);
		self.track.hash(&mut hasher);
		self.data.hash(&mut hasher);
		hasher.finalize()
	}

	/// # Slice Hash.
	///
	/// A quick hash of the samples that would wind up being exported, and
	/// nothing else.
	pub(crate) fn pcm_hash(&self) -> u32 {
		use std::hash::Hash;
		let mut hasher = crc32fast::Hasher::new();
		for sample in self.track_slice() {
			sample.as_array().hash(&mut hasher);
		}
		hasher.finalize()
	}

}



/// # Accessible Range.
///
/// Find the region of the disc (containing audio) that is accessible to the
/// drive, given its offset.
pub(super) fn accessible_range(toc: &Toc, offset: ReadOffset) -> Option<Range<i32>> {
	// The base leadin will usually be zero, but if there's a data session
	// before the first track, we'll want to start with the actual audio.
	let mut leadin =
		if matches!(toc.kind(), TocKind::DataFirst) {
			i32::try_from(toc.audio_leadin_normalized()).ok()
				.and_then(|n| n.checked_mul(i32::from(SAMPLES_PER_SECTOR)))?
		}
		else { 0 };

	// The leadout is what it is.
	let mut leadout = i32::try_from(toc.audio_leadout_normalized()).ok()
		.and_then(|n| n.checked_mul(i32::from(SAMPLES_PER_SECTOR)))?;

	// A negative offset won't be able to reach the beginning.
	if offset.is_negative() {
		leadin = leadin.checked_add(i32::from(offset.samples_abs()))?;
	}
	// A positive offset won't be able to reach the end.
	else {
		leadout = leadout.checked_sub(i32::from(offset.samples_abs()))?;
	}

	// Can't imagine this would ever not be the case, but might as well check.
	if leadin < leadout { Some(leadin..leadout) }
	else { None }
}

/// # Track Range to Rip Range.
fn track_rng_to_rip_range(track: Track) -> Option<Range<i32>> {
	let rng = track.sector_range_normalized();
	let rng =
		i32::try_from(rng.start).ok()
			.and_then(|n| n.checked_mul(i32::from(SAMPLES_PER_SECTOR)))
			.and_then(|n| n.checked_sub(i32::from(SAMPLE_OVERREAD)))?..
		i32::try_from(rng.end).ok()
			.and_then(|n| n.checked_mul(i32::from(SAMPLES_PER_SECTOR)))
			.and_then(|n| n.checked_add(i32::from(SAMPLE_OVERREAD)))?;
	Some(rng)
}

#[expect(clippy::cast_possible_truncation, reason = "False positive.")]
/// # Write WAV.
///
/// Write a complete WAV atomically using the usual rip export format.
pub(super) fn write_wave(dst: &Path, data: impl ExactSizeIterator<Item = Sample>)
-> Result<(), RipRipError> {
	use std::io::Write;

	const {
		// We cast to u32 below and subtract eight. Let's prove the size is
		// what it's supposed to be, since the declaration is ~500 lines
		// earlier. Haha.
		assert!(WAVE_HEADER.len() == 44, "BUG: `WAVE_HEADER` length != 44?");
	}

	// Save some typing. Haha.
	let write_error = || RipRipError::Write(dst.to_string_lossy().into_owned());

	// Byte length of the data portion.
	let data_len = u32::try_from(data.len()).ok()
		.and_then(|n| n.checked_mul(u32::from(BYTES_PER_SAMPLE)))
		.ok_or_else(write_error)?;

	// The total file length, except for the MAGIC and the four bytes this
	// number are going to be written to.
	let file_len = data_len.checked_add((WAVE_HEADER.len() as u32) - 8)
		.ok_or_else(write_error)?;

	let mut writer = CacheWriter::new(dst)?;
	{
		let mut buf = BufWriter::with_capacity(BUFFER_SIZE, writer.writer());

		// Write the header first.
		let mut header = WAVE_HEADER;
		header[4..8].copy_from_slice(&file_len.to_le_bytes());
		header[40..].copy_from_slice(&data_len.to_le_bytes());
		buf.write_all(&header).map_err(|_| write_error())?;

		// Now write all the samples.
		for sample in data {
			buf.write_all(&sample).map_err(|_| write_error())?;
		}

		// Done!
		buf.flush().map_err(|_| write_error())?;
	}
	writer.finish()
}
