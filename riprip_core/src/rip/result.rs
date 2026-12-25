/*!
# Rip Rip Hooray: Ripping Results.
*/

use cdtoc::{
	Toc,
	Track,
};
use crate::{
	AccurateRipVerification,
	CtdbVerification,
	RipOptions,
};
use fyi_msg::fyi_ansi::{
	ansi,
	csi,
	dim,
};
use std::{
	collections::BTreeMap,
	fmt,
	path::{
		Path,
		PathBuf,
	},
};
use super::TrackQuality;



/// # Track Rip Rates Likely.
const FLAG_LIKELY: u8 =    0b0001;

/// # Verification Meets Confidence Threshold.
const FLAG_CONFIDENT: u8 = 0b0010;

/// # AccurateRip Entry Exists.
const FLAG_AR: u8 =        0b0100;

/// # CTDB Entry Exists.
const FLAG_CTDB: u8 =      0b1000;



#[derive(Debug)]
/// # Saved Track Rips.
pub(crate) struct SavedRips {
	/// # Table of Contents.
	toc: Toc,

	/// # Tracks.
	tracks: BTreeMap<u8, SavedRip>,
}

impl fmt::Display for SavedRips {
	/// # Summary.
	///
	/// Alternate for screen, regular for logging.
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		// All destination file paths have the same length.
		let Some(width) = self.tracks.first_key_value()
			.map(|(_, v)| v.path().to_string_lossy().len())
		else {
			return Ok(());
		};

		// Loop the tracks!
		let mut total = 0;
		let mut good = 0;
		for (idx, res) in self.tracks() {
			if f.alternate() {
				total += 1;
				if (0 == *idx && res.is_likely()) || Some(true) == res.is_verified() {
					good += 1;
				}

				writeln!(
					f,
					concat!(dim!("  {:<width$}"), "  {}  {}"),
					res.path().display(),
					fmt::from_fn(|f| {
						if 0 == *idx {
							f.write_str(ansi!((reset, light_yellow) "          *"))
						}
						else if let Some(ar) = res.ar() {
							write!(
								f,
								concat!("      {color}{ar}", csi!()),
								color=
									if res.is_confident() { csi!(reset, light_green) }
									else                  { csi!(reset, light_yellow) },
								ar=ar,
							)
						}
						else {
							f.write_str(ansi!((reset, light_red) "          x"))
						}
					}),
					fmt::from_fn(|f| {
						if 0 == *idx {
							f.write_str(ansi!((reset, light_yellow) "       *"))
						}
						else if let Some(ctdb) = res.ctdb() {
							write!(
								f,
								concat!("     {color}{ctdb:03}", csi!()),
								color=
									if res.is_confident() { csi!(reset, light_green) }
									else                  { csi!(reset, light_yellow) },
								ctdb=ctdb,
							)
						}
						else {
							f.write_str(ansi!((reset, light_red) "       x"))
						}
					}),
					width=width,
				)?;
			}
			else if *idx == 0 { write!(f, "\n  {} (HTOA)", res.path().display())?; }
			else {
				write!(
					f,
					"\n  {}{}{}",
					res.path().display(),
					fmt::from_fn(|f|
						res.ar().map_or(
							Ok(()),
							|res| write!(f, "\n    AccurateRip {res}")
						)
					),
					fmt::from_fn(|f|
						res.ctdb().map_or(
							Ok(()),
							|res| write!(f, "\n    CUETools {res}")
						)
					),
				)?;
			}
		}

		// Footer, if alternate.
		if f.alternate() {
			// Add confirmation column headers.
			writeln!(
				f,
				concat!(
					"  {line: >width$}  AccurateRip  CUETools  ",
					csi!(dim), "(",
					"{color}{good}",
					ansi!((reset, dim) "/"),
					"{total}",
					dim!(")"),
				),
				line="",
				width=width,
				color=if good == 0 { csi!(reset, light_red) } else { csi!(reset, light_green) },
				good=good,
				total=total
			)
		}
		// Otherwise we're done.
		else { Ok(()) }
	}
}

impl SavedRips {
	/// # New.
	pub(crate) fn new(toc: Toc, tracks: BTreeMap<u8, SavedRip>) -> Option<Self> {
		if tracks.is_empty() { None }
		else { Some(Self { toc, tracks }) }
	}
}

impl SavedRips {
	/// # HTOA?
	///
	/// Returns `Some(true)` if HTOA exists and is likely, `Some(false)` if it
	/// exists, and `None` if it doesn't.
	pub(crate) fn htoa(&self) -> Option<bool> {
		let htoa = self.tracks.get(&0)?;
		Some(htoa.is_likely())
	}

	/// # Get Track.
	pub(crate) fn get(&self, idx: u8) -> Option<&SavedRip> {
		self.tracks.get(&idx)
	}

	/// # Length.
	pub(crate) const fn len(&self) -> usize { self.tracks.len() }

	/// # Toc.
	pub(crate) const fn toc(&self) -> &Toc { &self.toc }

	/// # Tracks.
	pub(crate) const fn tracks(&self) -> &BTreeMap<u8, SavedRip> { &self.tracks }
}



#[derive(Debug)]
/// # Saved Track Rip.
pub(crate) struct SavedRip {
	/// # File Path.
	path: PathBuf,

	#[expect(dead_code, reason = "TODO")]
	/// # Track.
	track: Track,

	/// # AccurateRip.
	ar: Option<AccurateRipVerification>,

	/// # CTDB.
	ctdb: Option<CtdbVerification>,

	/// # Flags.
	flags: u8,
}

impl SavedRip {
	/// # New Entry.
	pub(super) fn new(
		path: PathBuf,
		track: Track,
		mut ar: Option<AccurateRipVerification>,
		mut ctdb: Option<CtdbVerification>,
		quality: TrackQuality,
		opts: &RipOptions,
	) -> Self {
		let conf = opts.confidence();
		let mut flags = 0_u8;

		// Drop AR to None if no match.
		if let Some(v) = ar.as_ref() {
			flags |= FLAG_AR;
			if let Some(v) = v.confidence() {
				if conf <= v.get() { flags |= FLAG_CONFIDENT; }
			}
			else { ar = None; }
		}

		// Drop CTDB to None if no match.
		if let Some(v) = ctdb.as_ref() {
			flags |= FLAG_CTDB;
			if let Some(v) = v.confidence() {
				if u16::from(conf) <= v.get() { flags |= FLAG_CONFIDENT; }
			}
			else { ctdb = None; }
		}

		// Note likeliness.
		if quality.is_likely() { flags |= FLAG_LIKELY; }

		Self {
			path,
			track,
			ar,
			ctdb,
			flags,
		}
	}
}

impl SavedRip {
	/// # AccurateRip.
	pub(crate) const fn ar(&self) -> Option<&AccurateRipVerification> {
		self.ar.as_ref()
	}

	/// # CTDB.
	pub(crate) const fn ctdb(&self) -> Option<&CtdbVerification> { self.ctdb.as_ref() }

	/// # Likely?
	pub(crate) const fn is_likely(&self) -> bool {
		self.flags & FLAG_LIKELY == FLAG_LIKELY
	}

	/// # Confident?
	pub(crate) const fn is_confident(&self) -> bool {
		self.flags & FLAG_CONFIDENT == FLAG_CONFIDENT
	}

	/// # Verified?
	///
	/// Returns `Some(true)` if both verified and confident, `Some(false)` if
	/// verified but below the confidence threshold, and `None` if not
	/// verified at all.
	pub(crate) const fn is_verified(&self) -> Option<bool> {
		if self.ar.is_some() || self.ctdb.is_some() { Some(self.is_confident()) }
		else { None }
	}

	/// # Path.
	pub(crate) fn path(&self) -> &Path { &self.path }
}
