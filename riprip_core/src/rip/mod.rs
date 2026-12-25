/*!
# Rip Rip Hooray: Ripping
*/

pub(super) mod buf;
pub(super) mod ctdb;
pub(super) mod data;
mod iter;
pub(super) mod opts;
pub(super) mod manifest;
mod riplog;
mod quality;
pub(super) mod result;
pub(super) mod sample;


use cdtoc::{
	Toc,
	Track,
	TrackNumSet,
};
use crate::{
	AccurateRipVerification,
	CddaDriver,
	CtdbVerification,
	Disc,
	KillSwitch,
	macros::log,
	RipBuffer,
	RipOptions,
	RipRipError,
	RipState,
	SavedRip,
	SavedRips,
	SECTOR_OVERREAD,
	TrackRange,
};
use ctdb::{
	RepairResult,
	RepairSession,
};
pub(super) use ctdb::RepairError;
use dactyl::{
	NiceElapsed,
	NiceU32,
	NiceU64,
	traits::NiceInflection,
};
use fyi_msg::{
	fyi_ansi::{
		ansi,
		csi,
		dim,
	},
	AnsiColor,
	Msg,
	Progless,
};
use iter::OffsetRipIter;
use riplog::RipLog;
use quality::TrackQuality;
use std::{
	collections::BTreeMap,
	fmt,
	num::NonZeroU32,
	path::PathBuf,
	time::Instant,
};



/// # Sassy Setup Messages.
const STANDBY: [&str; 2] = [
	"Reconnoitering the rip…",
	"Ripticulating splines…",
];



/// # Rip Manager.
///
/// This holds the disc details, ripping options, etc., to coordinate the rip
/// action(s) when `Ripper::rip` is called.
pub(crate) struct Ripper<'a> {
	/// # Date Created.
	now: Instant,

	/// # Disc Details.
	disc: &'a Disc,

	/// # Options.
	opts: RipOptions,

	/// # Track Details.
	tracks: BTreeMap<u8, RipEntry>,

	/// # Repair Session.
	repair: Option<RepairSession>,

	/// # Total Sectors (across all passes, plus one)
	total: NonZeroU32,

	/// # Changed Tracks (Per Pass).
	changed: TrackNumSet,

	/// # Number of passes actually started.
	passes_run: u8,
}

impl<'a> Ripper<'a> {
	#[expect(clippy::cast_possible_truncation, reason = "False positive.")]
	/// # New!
	///
	/// Initialize from a disc and options.
	///
	/// This verifies the requested track list actually matches the disc, then
	/// counts up the total number of sectors being traversed, but that's it.
	/// The real work comes later.
	pub(crate) fn new(disc: &'a Disc, opts: &RipOptions) -> Result<Self, RipRipError> {
		// Build up entries for each track, prepopulating quality, etc., for
		// existing entries. We'll also be printing a temporary message since
		// it might take a while.
		let toc = disc.toc();
		let padding = u32::from(SECTOR_OVERREAD) * 2 - u32::from(opts.offset().sectors_abs());
		let tracks = opts.tracks()
			.iter()
			.map(|idx| RipEntry::new(toc, idx, padding).map(|e| (idx, e)))
			.collect::<Result<BTreeMap<u8, RipEntry>, RipRipError>>()?;
		if tracks.is_empty() { return Err(RipRipError::Noop); }

		// Last but not least, add up all the sectors to give us a total for
		// the progress bar during ripping. (The +1 is to leave room for some
		// title changes after the last read operation.)
		let total = tracks.values()
			.try_fold(0_u32, |acc, e| acc.checked_add(e.sectors))
			.and_then(|n| n.checked_mul(u32::from(opts.passes())))
			.and_then(|n| n.checked_add(1 + tracks.len() as u32))
			.and_then(NonZeroU32::new)
			.ok_or(RipRipError::RipOverflow)?;

		// CTDB repair session.
		let repair = RepairSession::new(toc, opts);

		Ok(Self {
			now: Instant::now(),
			disc,
			opts: *opts,
			tracks,
			repair,
			total,
			changed: TrackNumSet::new(),
			passes_run: 0,
		})
	}

	#[expect(clippy::cast_possible_truncation, reason = "Track count fits u32.")]
	/// # Rip All Passes and Tracks!
	///
	/// This sets up some shared buffers, the progress bar, etc., then loops
	/// through each "pass", and within that, loops through each track. In
	/// other words, this will rip tracks 1, 2, 3, 1, 2, 3, rather than 1, 1,
	/// 2, 2, 3, 3.
	///
	/// This approach results in more accurate reads and less wear and tear on
	/// the drive, but adds some complication and overhead, namely in that the
	/// large state data has to be opened/closed multiple times when doing
	/// multiple passes, except when there's only one track being worked on.
	///
	/// Whatever. It is what it is.
	///
	/// The actual read/writing logic is handled by `RipEntry::rip`, called by
	/// this method.
	///
	/// Aside from the ripping, this will also verify and export each track.
	///
	/// ## Errors
	///
	/// General read errors aren't a show-stopper, but if the drive doesn't
	/// support an operation at all — it's missing a feature, etc. — or there
	/// are I/O issues with the state data, etc., those will kill the process
	/// and be returned.
	pub(crate) fn rip(&mut self, progress: &Progless, killed: KillSwitch)
	-> Result<(), RipRipError> {
		// We should definitely have a first track, but if for some reason we
		// don't there's nothing more to do!
		let Some(first_track) = self.tracks.values().map(|t| t.track).next() else {
			std::hint::cold_path();
			return Ok(());
		};

		// Load a bunch of other stuff!
		let toc = self.disc.toc();
		progress.reset(self.total);
		progress.set_title(Some(Msg::new(("Initializing", AnsiColor::Misc199), standby_msg())));
		let mut state = RipState::new(toc, first_track, &self.opts)?;
		let mut share = RipShare::new(self.disc, progress, killed);

		// Before we run through the passes, let's set up the initial quality,
		// etc. But only if we're resuming.
		if self.opts.resume() {
			// Verify existing rips so we can check them off the list.
			let (_, missing) = self.preverify(
				toc,
				&mut state,
				&mut share,
				progress,
				killed,
			)?;

			// If any of the to-rip tracks are unverified and we've already
			// got state data for the whole album, give repair a go to see if
			// we can't jump straight to the end!
			if missing == 0  { self.try_ctdb(progress, killed); }

			// Reset the first track to the one we'll actually be ripping.
			if let Some(first_track) = self.tracks.values().find(|entry| ! entry.skippable()) {
				state.replace(first_track.track, &self.opts)?;
			}
			// Nothing? Great!
			else {
				progress.finish();
				eprintln!("\n"); // Add a line break.
				return Ok(());
			}
		}
		// Otherwise we can skip this step.
		else { progress.increment_n(self.tracks.len() as u32); }

		// Loop each pass!
		for pass in 1..=self.opts.passes() {
			// Fire up the log if we're logging.
			share.log.bump_pass();
			self.passes_run = pass;
			self.changed.clear();

			// Bump the pass in our shared data. We can skip the initial cache
			// bust if this entry is brand new, and we aren't no-resuming or
			// anything like that.
			share.bump_pass(&self.opts);
			if pass == 1 && state.is_new() && self.opts.resume() {
				share.force_bust = false;
			}

			// Loop each track!
			for entry in self.tracks.values_mut() {
				// Skip the work if we aborted or already confirmed the track
				// is complete.
				if entry.skippable() { continue; }
				if killed.killed() {
					progress.increment_n(entry.sectors);
					continue;
				}

				// Switch states if needed.
				if state.track() != entry.track {
					set_progress_title(progress, entry.track.number(), "Initializing…");
					state.replace(entry.track, &self.opts)?;
				}

				// Before hash.
				let before = if entry.track.is_htoa() { 0 } else { state.pcm_hash() };

				// Rip it! If the result comes back confirmed and we were
				// planning additional passes, we can increase the progress
				// (remove them from the todo) accordingly.
				if entry.rip(&mut share, &mut state, &self.opts)? {
					let skip = u32::from(self.opts.passes() - pass) * entry.sectors;
					if skip != 0 { progress.increment_n(skip); }
					let _res = share.progress.push_msg(happy_track_msg(entry));
				}

				// After hash.
				if ! entry.track.is_htoa() && state.pcm_hash() != before {
					self.changed.insert(entry.track.number());
				}
			}

			// If any of the track(s) were changed during the pass, and any
			// remain unverified, give repair a(nother) shot!
			if ! self.changed.is_empty() { self.try_ctdb(progress, killed); }

			// Flip the read order for next time?
			if pass < self.opts.passes() && self.opts.flip_flop() {
				let next =
					if self.opts.backwards() { "forwards" }
					else { "backwards" };
				log!(@trace [next] "Flipping read order for next pass.");
				self.opts = self.opts.with_backwards(! self.opts.backwards());

				// After the first pass, always resume, never reset.
				if pass == 1 {
					self.opts = self.opts.preserve_data();
				}
			}
		}

		progress.finish();

		// Add some line breaks if we printed any confirmation messages.
		if self.tracks.values().any(RipEntry::skippable) { eprintln!("\n"); }

		Ok(())
	}

	#[expect(clippy::cast_possible_truncation, reason = "False positive.")]
	/// # Status.
	///
	/// Check the status of each track and nothing else.
	pub(crate) fn status(&mut self, progress: &Progless, killed: KillSwitch)
	-> Result<(), RipRipError> {
		// We should definitely have a first track, but if for some reason we
		// don't there's nothing more to do!
		let Some(first_track) = self.tracks.values().map(|t| t.track).next() else {
			std::hint::cold_path();
			return Err(RipRipError::FirstTrackNum);
		};

		// Make sure we don't accidentally blow away any data while checking
		// the status. ;)
		self.opts = self.opts.preserve_data();

		// Load a bunch of other stuff!
		let toc = self.disc.toc();
		let _res = progress.try_reset(self.tracks.len() as u32);
		progress.set_title(Some(Msg::new(("Analyzing", AnsiColor::Misc199), standby_msg())));
		let mut state = RipState::new(toc, first_track, &self.opts)?;

		// Take a look!
		for entry in self.tracks.values_mut() {
			if killed.killed() { return Err(RipRipError::Killed); }

			if RipState::exists(toc, entry.track) {
				state.replace(entry.track, &self.opts)?;
				entry.preverify(&state, &self.opts)?;
			}

			progress.increment();
		}

		progress.finish();

		Ok(())
	}
}

impl Ripper<'_> {
	/// # Preverify Tracks.
	///
	/// Double-check existing rips (if resuming) before getting down to the
	/// business at hand, excluding any from the upcoming workload that have
	/// already been verified.
	///
	/// Returns the number of pre-verified tracks.
	fn preverify(
		&mut self,
		toc: &Toc,
		state: &mut RipState,
		share: &mut RipShare,
		progress: &Progless,
		killed: KillSwitch,
	) -> Result<(u8, u8), RipRipError> {
		let mut verified = 0;
		let mut missing = 0;
		for entry in self.tracks.values_mut() {
			if ! killed.killed() {
				if RipState::exists(toc, entry.track) {
					state.replace(entry.track, &self.opts)?;
					if entry.preverify(state, &self.opts)? {
						let _res = share.progress.push_msg(happy_track_msg(entry));
						progress.increment_n(entry.sectors * u32::from(self.opts.passes()));
						verified += 1;
					}
				}
				else { missing += 1; }
			}

			progress.increment();
		}

		// Disable the count-resetting options; they'll have triggered with
		// the above loads.
		self.opts = self.opts.preserve_data();

		// Mention if there are missing states.
		if missing != 0 {
			log!(
				@trace
				"Missing state data for {}.",
				missing.nice_inflect("track", "tracks"),
			);
		}

		Ok((verified, missing))
	}

	/// # CTDB Repair.
	///
	/// Try to automatically repair any not-quite-right track rips, marking
	/// them confirmed if successful.
	fn try_ctdb(&mut self, progress: &Progless, killed: KillSwitch) {
		// Don't bother if we're closing up shop, or every numbered track is
		// skippable.
		if
			killed.killed() ||
			self.tracks.values().all(|e| e.track.is_htoa() || e.skippable())
		{
			return;
		}

		// And don't bother if we don't have a session.
		let Some(session) = &mut self.repair else { return; };

		let toc = self.disc.toc();
		progress.set_title(Some(Msg::new(("Verifying", AnsiColor::Misc199), "Checking CTDB repair…")));

		// Build up a list of AR/CTDB verifications.
		let conf = self.opts.confidence();
		let mut verified_ar = TrackNumSet::new();
		let mut verified_ctdb = TrackNumSet::new();
		for e in self.tracks.values() {
			if e.ar.as_ref().is_some_and(|v| v.has_confidence(conf)) {
				verified_ar.insert(e.track.number());
			}
			if e.ctdb.as_ref().is_some_and(|v| v.has_confidence(u16::from(conf))) {
				verified_ctdb.insert(e.track.number());
			}
		}

		let res = session.check(
			toc,
			&self.opts,
			killed,
			self.changed,
			verified_ar,
			verified_ctdb,
		);
		if let Some(res) = res {
			let passes_left = u32::from(self.opts.passes().saturating_sub(self.passes_run));
			for entry in self.tracks.values_mut() {
				if Some(true) == entry.verify_repair(toc, &self.opts, &res) {
					let _res = progress.push_msg(happy_track_msg(entry));
					log!(@info "Successfully repaired track {:02}!", entry.track.number());
					progress.increment_n(passes_left * entry.sectors);
				}
			}
		}
	}
}

impl Ripper<'_> {
	/// # Summarize.
	///
	/// Print a colored bar, some numbers, and a status for the rip as a whole.
	/// This is displayed along with the `Disc` summary details once all work
	/// has completed.
	pub(crate) fn summarize(&self) {
		// Add up the totals
		let Some((q1, q2)) = self.tracks.values()
			.map(|t| t.quality)
			.reduce(|a, b| (a.0 + b.0, a.1 + b.1)) else { return; };

		// Print some words.
		let ripped = self.tracks.values().filter(|t| t.dst.is_some()).count();
		let passes =
			if self.opts.ctdb_repair() { self.passes_run }
			else { self.opts.passes() };
		let elapsed = NiceElapsed::from(self.now.elapsed());

		Msg::new(("Ripped", AnsiColor::Misc199), format!(
			"{}, {}, in {elapsed}.",
			ripped.nice_inflect("track", "tracks"),
			passes.nice_inflect("pass", "passes"),
		))
			.with_newline(true)
			.eprint();

		Msg::new(("Status", AnsiColor::Misc199), q2.summarize())
			.with_newline(true)
			.eprint();

		// Print the bar and legend(s).
		eprintln!("        {}", q2.bar());
		let legend = q2.legend(&q1);
		if let Some(legend_a) = legend.start() { eprintln!("        {legend_a}"); }
		eprintln!(concat!("        {} ", dim!("samples")), legend);

		// An extra line to give some separation between this task and the
		// next.
		eprintln!();
	}

	#[must_use]
	/// # Summarize Repairability?
	///
	/// If repair didn't happen and was "needed", return the reason why along
	/// with the number of parity candidates.
	pub(crate) fn summarize_repairability(&self, killed: KillSwitch)
	-> Option<RepairError> {
		// Repair isn't needed or already happened!
		if self.tracks.values().all(|e| e.track.is_htoa() || e.skippable()) {
			None
		}

		// Ask the session what's up.
		else if let Some(session) = &self.repair { session.error() }

		// If there's no session (and repair isn't disabled), must not
		// have any associated parity data.
		else if self.opts.ctdb_repair() { Some(RepairError::NoParity) }

		// If repair was disabled, let's check to see whether or not
		// parity is even available.
		else if
			! killed.killed() &&
			RepairSession::parity_exists(self.disc.toc(), &self.opts)
		{
			Some(RepairError::Disabled)
		}

		// The user wants to quit early, let 'em. Haha.
		else { None }
	}

	#[expect(clippy::type_complexity, reason = "It is only used internally.")]
	/// # Summarize Per-Track Status.
	///
	/// Print a simple table of each track and its status.
	pub(crate) fn summarize_status(&self) {
		use std::io::Write;

		// Green if verified, yellow otherwise.
		macro_rules! color {
			( $v:ident ) => ( if $v { csi!(light_green) } else { csi!(light_yellow) } );
		}

		let writer = std::io::stderr();
		let mut handle = writer.lock();

		let conf = self.opts.confidence();
		let zero = NiceU32::from(0_u32);

		//             Idx Bad      Maybe    Likely,  AR                               CTDB.
		let rows: Vec<(u8, NiceU32, NiceU32, NiceU32, Option<&AccurateRipVerification>, Option<&CtdbVerification>)> =
			self.tracks.values()
			.map(|t| {
				let idx = t.track.number();
				let (_, q) = t.quality;
				let ar = t.ar.as_ref();
				let ctdb = t.ctdb.as_ref();
				let likely = NiceU32::from(q.confirmed() + q.likely());
				let maybe = NiceU32::from(q.maybe());
				let bad =
					if maybe == zero && likely == zero { zero }
					else { NiceU32::from(q.bad()) };

				(idx, bad, maybe, likely, ar, ctdb)
			})
			.collect();

		// Find the max widths so we can align pretty.
		let mut wbad: usize = "BAD".len();
		let mut wmaybe: usize = "MAYBE".len();
		let mut wlikely: usize = "LIKELY".len();
		for (_, bad, maybe, likely, _, _) in &rows {
			wbad = usize::max(wbad, bad.len());
			wmaybe = usize::max(wmaybe, maybe.len());
			wlikely = usize::max(wlikely, likely.len());
		}

		// Print each track.
		for (idx, bad, maybe, likely, ar, ctdb) in rows {
			// No status?
			if bad == zero && maybe == zero && likely == zero {
				writeln!(
					&mut handle,
					concat!("{:02}  ", dim!("{:>wbad$}  {:>wmaybe$}  {:>wlikely$}           --        --")),
					idx,
					"--",
					"--",
					"--",
					wbad=wbad,
					wmaybe=wmaybe,
					wlikely=wlikely,
				).unwrap();
			}
			// Status!
			else {
				let verified = conf <= max_confidence(ar, ctdb);
				writeln!(
					&mut handle,
					concat!(
						"{idx:02}  ",
						csi!(light_red), "{bad:>wbad$}  ",
						csi!(dark_orange), "{maybe:>wmaybe$}  ",
						"{color}{likely:>wlikely$}",
						csi!(), "        {ar}       {ctdb}",
					),
					idx=idx,
					bad=bad.as_str(),
					maybe=maybe.as_str(),
					color=color!(verified),
					likely=likely.as_str(),
					ar=fmt::from_fn(|f| {
						if let Some(ar) = ar && ar.confidence().is_some() {
							write!(
								f,
								concat!("{color}{ar}", csi!()),
								color=color!(verified),
								ar=ar,
							)
						}
						else { f.write_str(ansi!((light_red) "    x")) }
					}),
					ctdb=fmt::from_fn(|f| {
						if let Some(ctdb) = ctdb && ctdb.confidence().is_some() {
							write!(
								f,
								concat!("{color}{ctdb}", csi!()),
								color=color!(verified),
								ctdb=ctdb,
							)
						}
						else { f.write_str(ansi!((light_red) "  x")) }
					}),
					wbad=wbad,
					wmaybe=wmaybe,
					wlikely=wlikely,
				).unwrap();
			}
		}

		// Headers.
		writeln!(
			&mut handle,
			"    {:>w$}  AccurateRip  CUETools",
			" ",
			w=wbad + 2 + wmaybe + 2 + wlikely,
		).unwrap();

		// One more line for good measure.
		writeln!(&mut handle).unwrap();
		handle.flush().unwrap();
	}

	/// # Finish.
	///
	/// Dissolve the instance and return the tracks we actually exported, along
	/// with their confirmation details. Specifically, this returns the file
	/// path and AccurateRip/CTDB match counts, indexed by track number.
	pub(crate) fn finish(self) -> Option<SavedRips> {
		SavedRips::new(
			self.disc.toc().clone(),
			self.tracks.into_values()
				.filter_map(|v| {
					let dst = v.dst?;
					Some((v.track.number(), SavedRip::new(
						dst,
						v.track,
						v.ar,
						v.ctdb,
						v.quality.1,
						&self.opts,
					)))
				})
				.collect(),
		)
	}
}



/// # Basic Track Rip Info.
///
/// This is basically a track state's state, without all the pesky data bloat.
/// The `Ripper` structure uses this so it can broadly know where everything
/// stands, without the cost of perpetually holding the _full_ data for an
/// entire album or anything crazy like that.
struct RipEntry {
	/// # Destination Path.
	dst: Option<PathBuf>,

	/// # Track Details.
	track: Track,

	/// # Number of Sectors.
	sectors: u32,

	/// # Quality (Before and After).
	quality: (TrackQuality, TrackQuality),

	/// # AccurateRip Confidence.
	ar: Option<AccurateRipVerification>,

	/// # CTDB Confidence.
	ctdb: Option<CtdbVerification>,

	/// # Repairs.
	repairs: usize,
}

impl RipEntry {
	/// # New!
	///
	/// Try loading the previous rip (unless we aren't resuming) to grab the
	/// stats, and if confirmed, recrunch AccurateRip/CTDB so we can avoid
	/// having to ever look at it again.
	///
	/// ## Errors
	///
	/// This will return an error if the track is not in the TOC or the state
	/// file exists but is corrupt.
	fn new(toc: &Toc, idx: u8, padding: u32) -> Result<Self, RipRipError> {
		let track =
			if idx == 0 { toc.htoa() }
			else { toc.audio_track(usize::from(idx)) }
			.ok_or(RipRipError::NoTrack(idx))?;

		// Make sure the padded sector count fits u32. The state will do this
		// too, but a little redundancy isn't the end of the world.
		let sectors = u32::try_from(track.duration().sectors()).ok()
			.and_then(|n| n.checked_add(padding))
			.ok_or(RipRipError::RipOverflow)?;

		// Set the initial quality to bad; we'll fix this before getting
		// started.
		let samples = u32::try_from(track.duration().samples())
			.ok()
			.and_then(NonZeroU32::new)
			.ok_or(RipRipError::RipOverflow)?;
		let quality = TrackQuality::new_bad(samples);

		Ok(Self {
			dst: None,
			track,
			sectors,
			quality: (quality, quality),
			ar: None,
			ctdb: None,
			repairs: 0,
		})
	}
}

impl RipEntry {
	/// # Rip!
	///
	/// Of the million different `rip` methods spread throughout this program,
	/// we've finally reached THE ONE THAT RIPS! Haha.
	///
	/// In other words, this what decides which sectors need to be read from
	/// the disc, and does it, saving them to the state at the correct read
	/// offset.
	///
	/// It runs sector-by-sector, skipping any blocks that contain nothing but
	/// confirmed or likely samples.
	///
	/// It also handles verbose logging, verification, and track export. (Plus
	/// if there are changes, it will resave the state file.)
	///
	/// Returns `true` if the track has been confirmed.
	///
	/// ## Errors
	///
	/// This will bubble up any errors encountered, except run-of-the-mill
	/// sector read or sync errors, which are simply recorded to the state as
	/// "bad" and/or skipped.
	fn rip(&mut self, share: &mut RipShare, state: &mut RipState, opts: &RipOptions)
	-> Result<bool, RipRipError> {
		// Update the title.
		let title = format!(
			"{}{}{}…",
			if share.pass == 1 && state.is_new() { "Ripping fresh" } else { "Re-ripping" },
			if opts.passes() == 1 { String::new() } else { format!(", pass #{}", share.pass) },
			if opts.backwards() { ", backwards, and in heels" } else { "" },
		);
		set_progress_title(share.progress, self.track.number(), &title);

		let mut any_read = false;
		let before = state.quick_hash();
		let rip_rng = state.sector_rip_range();

		for (read_lsn, sector) in state.offset_rip_iter(opts)? {
			// We can skip this block if the user aborted or there's
			// nothing to refine.
			if
				share.killed.killed() ||
				sector.iter().all(|v| v.is_likely(opts.rereads()))
			{
				share.progress.increment();
				continue;
			}

			// We might need to bust the cache before reading any track data.
			// This will trigger if the cache size has been set, we're doing
			// more than one pass, and either didn't read enough sectors on the
			// last pass to fill the buffer, or are reading the same track
			// back-to-back.
			if ! any_read {
				if let Some(cache_len) = share.should_bust_cache(self.track.number(), opts) {
					set_progress_title(
						share.progress,
						self.track.number(),
						"Busting the cache…",
					);
					share.buf.cache_bust(
						share.cdda,
						cache_len,
						&rip_rng,
						share.leadout,
						opts.backwards(),
						share.killed,
					);
					set_progress_title(share.progress, self.track.number(), &title);
				}
				else { share.last_read_track = self.track.number(); }
			}

			// Read and patch!
			any_read = true;
			share.pass_reads += 1;
			match share.buf.read_sector(share.cdda, read_lsn, opts) {
				// Good is good!
				Ok(all_good) => if ! share.killed.killed() {
					// Patch the data, unless the user just aborted, as that
					// will probably have messed up the data.
					for (old, (new, c2_err)) in sector.iter_mut().zip(share.buf.samples()) {
						old.update(new, c2_err, all_good);
					}
				},
				// Silently skip generic read errors.
				Err(RipRipError::CdRead) => {
					log!(@error "{read_lsn:06} {}", RipRipError::CdRead);
				},
				Err(RipRipError::SubchannelDesync) => {
					log!(@error "{read_lsn:06} {}", RipRipError::SubchannelDesync);
				},
				// Abort for all other kinds of errors.
				Err(e) => return Err(e),
			}

			// Count up the issues for this sector.
			if opts.verbose() {
				let mut total_bad = 0;
				let mut total_wishy = 0;
				for v in sector {
					if v.is_bad() { total_bad += 1; }
					else if v.is_confused() { total_wishy += 1; }
				}
				if total_bad != 0 || total_wishy != 0 {
					share.log.bump_problems(self.track, read_lsn, total_bad, total_wishy);
				}
			}

			share.progress.increment();
		}

		// Reverify if we changed any data, or haven't verified yet.
		self.quality.1 = state.track_quality(opts);
		if self.ar.is_none() || self.ctdb.is_none() || before != state.quick_hash() {
			self.verify(state, opts, share.progress);
		}

		// Save the state if we changed any data.
		let changed = before != state.quick_hash();
		if changed {
			// Resave the state.
			set_progress_title(
				share.progress,
				self.track.number(),
				"Saving the state…",
			);
			let _res = state.save_state();
		}

		// Don't forget to extract the track. Do this after every pass
		// in case people want to fuck with CUETools immediately.
		if self.dst.is_none() || changed {
			self.dst.replace(state.save_track()?);
		}

		Ok(self.skippable())
	}

	/// # Skippable?
	///
	/// Returns `true` if we have already loaded/exported this rip, and at last
	/// check all of its samples were confirmed or likely.
	///
	/// In other words, this is an all-or-nothing equivalent to the sector-by-
	/// sector skipping that would normally happen. Aside from avoiding an
	/// unnecessary loop, this prevents us having to read/decompress/deserialize
	/// the state data at all.
	const fn skippable(&self) -> bool {
		self.dst.is_some() && self.quality.1.is_confirmed()
	}

	/// # Update Coverage.
	///
	/// Set the AccurateRip and CTDB matches, and if they meet the specified
	/// confidence, update coverage and quality to match. Returns `true` if
	/// the confidence was met.
	fn update_coverage(
		&mut self,
		opts: &RipOptions,
		ar: Option<AccurateRipVerification>,
		ctdb: Option<CtdbVerification>,
	) -> bool {
		// Does not apply to HTOA tracks.
		if self.track.is_htoa() { return false; }

		self.ar = ar;
		self.ctdb = ctdb;
		if opts.confidence() <= max_confidence(self.ar.as_ref(), self.ctdb.as_ref()) {
			self.quality.1 = TrackQuality::new_confirmed(self.quality.1.total());
			return true;
		}

		false
	}

	/// # Verify Entry.
	///
	/// Unless this is the HTOA track, this will try to match the rip against
	/// the AccurateRip and CUETools databases, updating the match counts, if
	/// any. It will also mark the track as confirmed if it is, allowing us to
	/// skip any further work on it.
	///
	/// This will return `true` if verified.
	fn verify(&mut self, state: &RipState, opts: &RipOptions, progress: &Progless)
	-> bool {
		set_progress_title(progress, self.track.number(), "Verifying the rip…");

		// HTOA isn't verifiable. Boo.
		if self.track.is_htoa() { return false; }

		// Check AccurateRip and CTDB in separate threads.
		let (ar, ctdb) = verify_track(self.track, state, false);
		self.update_coverage(opts, ar, ctdb)
	}

	/// # Pre-Verify Entry.
	///
	/// Check out the initial state of the rip before doing any new work. If
	/// previous work was done, update the starting quality to match.
	///
	/// Returns `true` if the track is already confirmed w/ AccurateRip or
	/// CUETools, `false` if not.
	///
	/// ## Errors
	///
	/// If the track is confirmed it will be exported here and now; an error
	/// will be returned in the unlikely event that fails.
	fn preverify(&mut self, state: &RipState, opts: &RipOptions)
	-> Result<bool, RipRipError> {
		if ! state.is_new() {
			log!(@debug "Analyzing rip state for track {}.", self.track.number());
			let (ar, ctdb) = verify_track(self.track, state, false);

			// If verified, update the initial state accordingly.
			if self.update_coverage(opts, ar, ctdb) {
				self.quality.0 = self.quality.1;
				self.dst.replace(state.save_track()?);
				self.repairs = state.repaired_samples();
				return Ok(true);
			}

			// Otherwise just calculate the qualities fresh.
			let tmp = state.track_quality(opts);
			self.quality = (tmp, tmp);
		}

		Ok(false)
	}

	/// # Verify Entry (Post-Repair).
	///
	/// This method loads a `RipState` populated with the (allegedly) repaired
	/// audio data, replacing the original if the repaired samples verify
	/// against the AccurateRip/CTDB checksums.
	fn verify_repair(&mut self, toc: &Toc, opts: &RipOptions, res: &RepairResult)
	-> Option<bool> {
		if self.quality.1.is_confirmed() { return Some(false); }

		// This should always return none unless there are actual changes.
		let (state, repairs) = RipState::from_repair(toc, self.track, opts, res)?;
		if repairs.is_empty() {
			std::hint::cold_path();
			return None;
		}

		log!(
			@debug
			"Rechecking track {} with {}.",
			self.track.number(),
			repairs.len().nice_inflect("repaired sample", "repaired samples")
		);

		let (ar, ctdb) = verify_track(self.track, &state, false);
		if opts.confidence() <= max_confidence(ar.as_ref(), ctdb.as_ref()) {
			log!(
				@trace [ar, ctdb, opts.confidence()]
				"Verified repairs for track {}.{}",
				self.track.number(),
				fmt::from_fn(|f| {
					for (idx, old, new) in &repairs {
						write!(
							f,
							"\n  {idx:09}  +0x{:08X}  -{old:#?}",
							u32::from_le_bytes(*new),
						)?;
					}
					Ok(())
				}),
			);

			// Sync the changes, export the wave, and replace the state.
			self.update_coverage(opts, ar, ctdb);
			self.dst.replace(state.save_track().ok()?);
			self.repairs = repairs.len();
			let _res = state.save_repair_state();

			Some(true)
		}
		else {
			if ar.is_none() && ctdb.is_none() {
				log!(
					@trace
					"Unable to verify repaired track {}.",
					self.track.number(),
				);
			}
			else {
				log!(
					@trace [ar, ctdb, opts.confidence()]
					"Repaired track {} verified, but with insufficient confidence.",
					self.track.number(),
				);
			}

			Some(false)
		}
	}
}



/// # Rip Share.
///
/// This groups together all the shared elements needed exclusively during the
/// ripping run(s), eliminating the need to share ten million separate
/// variables between methods. Haha.
///
/// This does have some innate utility, however. It keeps track of the number
/// of reads made across all tracks during a given pass, as well as the last
/// track to have made a read, which we can then use to determine whether or
/// not cache busting is necessary.
///
/// (Unlike serial CD-rippers, we'd only ever read the same track twice in a
/// row, or sector twice in a row, if they're literally the only things left to
/// rip. We can usually get away with a lot less busting as a result.)
struct RipShare<'a> {
	/// # Buffer.
	buf: RipBuffer,

	/// # Event Log.
	log: RipLog,

	/// # Leadout Sector.
	leadout: i32,

	/// # Pass Number.
	pass: u8,

	/// # Reads This Pass.
	pass_reads: u32,

	/// # Force Bust?
	///
	/// When true, a cache bust will be attempted on the next read.
	force_bust: bool,

	/// # Last Read Track Number.
	last_read_track: u8,

	/// # CDIO Instance.
	cdda: &'a CddaDriver,

	/// # Progress Instance.
	progress: &'a Progless,

	/// # Killswitch.
	killed: KillSwitch,
}

impl<'a> RipShare<'a> {
	#[expect(clippy::cast_possible_wrap, reason = "False positive.")]
	/// # New Instance.
	const fn new(disc: &'a Disc, progress: &'a Progless, killed: KillSwitch) -> Self {
		Self {
			buf: RipBuffer::new(),
			log: RipLog::new(),
			leadout: disc.toc().audio_leadout_normalized() as i32,
			pass: 0,
			pass_reads: 0,
			force_bust: false,
			last_read_track: u8::MAX,
			cdda: disc.cdda(),
			progress,
			killed,
		}
	}

	/// # Bump Pass.
	///
	/// Increment the pass number, and potentially set the force-bust flag if
	/// the previous run failed to conduct enough reads to moot the cache on
	/// its own. (The flag exists so that we can clear the count straight away,
	/// and deal with busting if and when we actually need to read something.)
	const fn bump_pass(&mut self, opts: &RipOptions) {
		// Force a cache bust if we didn't read enough during the previous pass
		// or are just getting started.
		let len = opts.cache_sectors();
		self.force_bust = len != 0 && self.pass_reads < len;
		self.pass_reads = 0;

		// Bump the pass.
		self.pass += 1;
	}

	/// # Should Bust Cache?
	///
	/// This method is only called at most once per track per pass, just before
	/// the first read operation (if there is one).
	///
	/// If the previous pass did not read enough samples to moot the cache on
	/// its own, or if the current track was the last track to be ripped (i.e.
	/// back-to-back), this will return the number of (random) sectors that
	/// need to be read to bust the cache.
	///
	/// Otherwise — most of the time — it will return `None`.
	const fn should_bust_cache(&mut self, track: u8, opts: &RipOptions) -> Option<u32> {
		if self.force_bust || track == self.last_read_track {
			self.force_bust = false;
			self.last_read_track = track;
			let len = opts.cache_sectors();
			if 0 == len { None }
			else { Some(len) }
		}
		else { None }
	}
}



/// # Happy Track Message.
///
/// This returns a message for a track that has been confirmed.
fn happy_track_msg(entry: &RipEntry) -> Msg {
	Msg::new(
		("Accurate", AnsiColor::LightGreen),
		format!(
			"Track #{:02} has been successfully rescued.{}",
			entry.track.number(),
			fmt::from_fn(|f|
				if entry.repairs == 0 { Ok(()) }
				else {
					write!(
						f,
						concat!(dim!(" (fixed "), "{len}", dim!(" sample{s})")),
						len=NiceU64::from(entry.repairs),
						s=if entry.repairs == 1 { "" } else { "s" },
					)
				}
			)
		),
	)
		.with_newline(true)
}

#[expect(clippy::cast_possible_truncation, reason = "False positive.")]
/// # Max Confidence.
///
/// Return the largest confidence value.
const fn max_confidence(
	ar: Option<&AccurateRipVerification>,
	ctdb: Option<&CtdbVerification>,
) -> u8 {
	let mut max = 0;

	if
		let Some(ctdb) = ctdb &&
		let Some(conf) = ctdb.confidence() &&
		(max as u16) < conf.get()
	{
		// AccurateRip tops out at 99, so we can leave early.
		if 99 <= conf.get() { return 99; }
		max = conf.get() as u8;
	}

	if
		let Some(ar) = ar &&
		let Some(conf) = ar.confidence() &&
		max < conf.get()
	{
		max = conf.get();
	}

	max
}

/// # Set Progress Title.
///
/// Most of our progress bars share a common prefix based on the track number,
/// so this just abstracts away some of the tedium of generating that.
fn set_progress_title(progress: &Progless, idx: u8, msg: &str) {
	progress.set_title(Some(Msg::new(
		(format!("Track {idx:02}").as_str(), AnsiColor::Misc199),
		msg
	)));
}

/// # Stand By Message.
///
/// Pick a (reasonably) random message to display while setting up the rip.
fn standby_msg() -> &'static str {
	let idx = usize::try_from(utc2k::unixtime()).map_or(0, |n| n % STANDBY.len());
	STANDBY[idx]
}

/// # Track Number to Bitflag.
///
/// Redbook audio CDs can only have a maximum of 99 tracks — or 100 if we count
/// the HTOA as #0 — so we can represent all possible combinations using a
/// single `u128` bitflag. Aside from being `Copy`, this saves us the trouble
/// of having to sort/dedup some sort of vector-like structure.
///
/// This method converts a `u8` decimal into the equivalent flag. Out of range
/// values are silently treated as zero.
const fn track_idx_to_bits(idx: u8) -> u128 {
	if TrackRange::MAX < idx { 0 }
	else { 2_u128.pow(idx as u32) }
}

/// # Verify Track.
///
/// Check the track rip against both the AccurateRip and CUETools databases.
/// To improve performance, this performs each check in a separate thread.
fn verify_track(track: Track, state: &RipState, quiet: bool)
-> (Option<AccurateRipVerification>, Option<CtdbVerification>) {
	std::thread::scope(|s| {
		let ar = s.spawn(|| AccurateRipVerification::verify(
			state.toc(),
			track,
			state.track_slice(),
			quiet,
		));
		let ctdb = s.spawn(|| CtdbVerification::verify(
			state.toc(),
			track,
			state.rip_slice(),
			quiet,
		));
		(
			ar.join().ok().flatten(),
			ctdb.join().ok().flatten(),
		)
	})
}
