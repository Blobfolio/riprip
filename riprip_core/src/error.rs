/*!
# Rip Rip Hooray: Errors
*/

use cdtoc::TocError;
use fyi_msg::{
	fyi_ansi::{
		ansi,
		csi,
		dim,
	},
	Msg,
};
use std::{
	error::Error,
	fmt,
};



/// # Help Text.
const HELP: &str = concat!(r#"
    n__n_
   /  = =\     "#, csi!(199), "Rip Rip Hooray!", ansi!((cornflower_blue) " v", env!("CARGO_PKG_VERSION")), r#"
  /   ._Y_)    Accurate, incremental audio
 /      "\     CD ripping and recovery.
(_/  (_,  \
  \      ( \_,--""""--.
 ,-`.___,-` )-.______.'
 `-,'   `-_-'
"#, ansi!((dim, violet) "
-------------------------------------------------------------------------------"), ansi!((violet) "
USAGE:"), ansi!((dim, violet) "
-------------------------------------------------------------------------------"), "
    riprip [OPTIONS]
", ansi!((dim, violet) "
-------------------------------------------------------------------------------"), ansi!((violet) "
BASIC SETTINGS:"), ansi!((dim, violet) "
-------------------------------------------------------------------------------"), r#"
    -r, --rereads <[ABS],[MUL]>
                      Re-read sectors on subsequent passes until A) they have
                      been independently verified with AccurateRip or CUETools;
                      or B) the same allegedly-good values have been read at
                      least <ABS> times, and <MUL> times more often than any
                      contradictory "good" values. The value may omit the
                      number on either side of the comma to keep the default,
                      or be a single number to alter only the <ABS>.
                      [default: 2,2; range: 1..=20,1..=10]"#, ansi!((dim, violet) "
                      ---------------------------------------------------------"), "
    -p, --passes <NUM>
                      Automate re-ripping by executing up to <NUM> passes for
                      each track while any samples remain unread or
                      unconfirmed. [default: 1; max: 16]", ansi!((dim, violet) "
                      ---------------------------------------------------------"), "
    -t, --tracks <NUM(s),RNG>
                      Rip one or more specific tracks (rather than the whole
                      disc). Values can be expressed as a comma-separated
                      list, inclusive range, and/or individually, like", dim!("
                          -t2,3,4
                          -t2-4
                          -t2 -t3 -t4
                      "), "Track 0 can be used to rip the HTOA, if any.
                      [default: the whole disc]
", ansi!((dim, violet) "
-------------------------------------------------------------------------------"), ansi!((violet) "
WHEN ALL ELSE FAILS:"), ansi!((dim, violet) "
-------------------------------------------------------------------------------"), "
        --backwards   Reverse the sector read order when ripping a track,
                      starting at end, and ending at the start.", ansi!((dim, violet) "
                      ---------------------------------------------------------"), "
        --flip-flop   Alternate the sector read order between passes, forwards
                      then backwards then forwards then backwards… This has no
                      effect unless ", dim!("-p"), "/", dim!("--passes"), " is at least two.", ansi!((dim, violet) "
                      ---------------------------------------------------------"), "
        --no-resume   Ignore any previous rip states, starting over from
                      scratch.", ansi!((dim, violet) "
                      ---------------------------------------------------------"), r#"
        --reset       Flip "likely" samples back to "maybe", keeping their
                      values, but resetting all counts to one. This is a softer
                      alternative to "#, dim!("--no-resume"), ", and will not affect tracks
                      confirmed by AccurateRip/CUETools.", ansi!((dim, violet) "
                      ---------------------------------------------------------"), "
        --strict      Consider C2 errors an all-or-nothing proposition for the
                      sector as a whole, marking all samples bad if any of them
                      are bad. This is most effective when applied consistently
                      from the initial rip and onward.
", ansi!((dim, violet) "
-------------------------------------------------------------------------------"), ansi!((violet) "
DRIVE SETTINGS:"), ansi!((dim, violet) "
-------------------------------------------------------------------------------"), "
    -c, --cache <NUM> Drive cache can interfere with re-read accuracy. If your
                      drive caches data, use this option to specify its buffer
                      size so Rip Rip can try to mitigate it. Values with an
                      M suffix are treated as MiB, otherwise KiB are assumed.
                      [default: auto or 0; max: 65,535]", ansi!((dim, violet) "
                      ---------------------------------------------------------"), "
    -d, --dev <PATH>  The device path for the optical drive containing the CD
                      of interest, like ",
                      cfg_select! { windows => "D:", _ => "/dev/sr0" },
                      ". [default: auto]", ansi!((dim, violet) "
                      ---------------------------------------------------------"), "
    -o, --offset <SAMPLES>
                      The AccurateRip, et al, sample read offset to apply to
                      data retrieved from the drive.
                      [default: auto or 0; range: ±5880]
", ansi!((dim, violet) "
-------------------------------------------------------------------------------"), ansi!((violet) "
UNUSUAL SETTINGS:"), ansi!((dim, violet) "
-------------------------------------------------------------------------------"), "
        --confidence <NUM>
                      Consider a track accurately ripped — i.e. stop working on
                      it — when AccurateRip and/or CUETools matches are found
                      with a confidence of at least <NUM>. (The parity data
                      used for repair must likewise meet this threshold.) Raise
                      <NUM> if you personally fucked up the database(s) with
                      prior bad rips, otherwise stick with the default. Haha.
                      [default: 3; range: 1..=10]", ansi!((dim, violet) "
                      ---------------------------------------------------------"), "
        --no-ctdb-repair
                      Do not try to correct complete-but-inaccurate rips using
                      parity data from the CUETools database.", ansi!((dim, violet) "
                      ---------------------------------------------------------"), "
        --sync        Confirm sector positioning with subchannel data (when
                      available) to make sure the drive is actually reading
                      from the right place, and ignore the data if not. This is
                      prone to false-positives — subchannel data is easily
                      corrupted — so only recommended when disc rot, rather
                      than wear-and-tear, is the sole cause of your woes.
", ansi!((dim, violet) "
-------------------------------------------------------------------------------"), ansi!((violet) "
MISCELLANEOUS:"), ansi!((dim, violet) "
-------------------------------------------------------------------------------"), "
    -h, --help        Print help information to STDOUT and exit.", ansi!((dim, violet) "
                      ---------------------------------------------------------"), "
    -v, --verbose     Print a detailed log of the proceedings — including
                      which specific samples and sectors are having trouble —
                      to STDOUT so you can redirect it to a location of your
                      choosing, e.g. ", ansi!((cyan) "riprip -v > out.log"), ". May be specified up
                      to four times for more detail.", ansi!((dim, violet) "
                      ---------------------------------------------------------"), "
    -V, --version     Print version information to STDOUT and exit.", ansi!((dim, violet) "
                      ---------------------------------------------------------"), "
        --no-metadata Do not try to read/parse CD-Text, MCN, and track ISRC
                      metadata from the disc. This can speed up initialization,
                      particularly for discs with a lot of damage.", ansi!((dim, violet) "
                      ---------------------------------------------------------"), "
        --no-rip      Print the basic drive and disc information to STDERR and
                      exit (without ripping anything).", ansi!((dim, violet) "
                      ---------------------------------------------------------"), "
        --no-summary  Skip the drive and disc summary and jump straight to
                      ripping.", ansi!((dim, violet) "
                      ---------------------------------------------------------"), "
        --status      Print the status of the individual track rips (that you
                      presumably already started) to STDERR and exit. Note that
                      only the ", dim!("--no-summary"), ", ", dim!("--confidence"), ", and ", dim!("-r"), "/", dim!("--rereads"), "
                      options have any meaning in this mode.
", ansi!((dim, violet) "
-------------------------------------------------------------------------------"), ansi!((violet) "
EARLY EXIT:"), ansi!((dim, violet) "
-------------------------------------------------------------------------------"), "
    If you don't have time to let a rip finish naturally, press ", ansi!((dark_orange) "CTRL"), "+", ansi!((dark_orange) "C"), " to stop
    it early. Your progress will still be saved, there just won't be as much of
    it. Haha.
");



#[derive(Debug, Clone, Eq, PartialEq)]
/// # Errors.
pub enum RipRipError {
	/// # Invalid barcode.
	Barcode,

	/// # Bug!
	Bug(&'static str),

	/// # Internal.
	Internal(&'static str, String),

	/// # C2 296 Isn't Supported.
	C2Mode296,

	/// # Cache directory.
	Cache,

	/// # Cache Path.
	CachePath(String),

	/// # CDTOC passthrough.
	Cdtoc(TocError),

	/// # CD-Text error.
	CdText,

	/// # CD read error.
	CdRead,

	/// # CD read operation permission failure.
	CdReadNotPermitted,

	/// # CD read operation support failure.
	CdReadUnsupported,

	/// # Invalid device.
	Device(String),

	/// # Unable to open device.
	DeviceOpen(Option<String>),

	/// # Unsupported Disc.
	DiscMode,

	/// # Invalid drive model.
	DriveModel,

	/// # Invalid drive revision.
	DriveRevision,

	/// # Invalid drive vendor.
	DriveVendor,

	/// # Unable to get first track number.
	FirstTrackNum,

	/// # Invalid ISRC.
	Isrc,

	/// # User Abort.
	Killed,

	/// # Unable to get leadout.
	Leadout,

	/// # Noop.
	Noop,

	/// # No Track.
	NoTrack(u8),

	/// # Unable to obtain the number of tracks.
	NumTracks,

	/// # Read Offset.
	ReadOffset,

	/// # Numbers can't be converted to the necessary types.
	RipOverflow,

	/// # State Corruption.
	StateCorrupt(u8),

	/// # State Save.
	StateSave(u8),

	/// # State Version.
	StateVersion(u8),

	/// # Subchannel Desync.
	SubchannelDesync,

	/// # Invalid/unsupported track format.
	TrackFormat(u8),

	/// # Invalid track LBA.
	TrackLba(u8),

	/// # Invalid track number.
	TrackNumber(u8),

	/// # Writing to disk.
	Write(String),

	/// # Test Unit Readiness Ambiguous.
	///
	/// This is a special signal used to indicate that a device might not be
	/// ready to do its thing yet.
	///
	/// Optionally includes the `key`, `asc`, and `ascq` sense data.
	TestUnitNotReady(Option<[u8; 3]>),

	/// # Test Unit Ready Timeout.
	TestUnitTimeout,

	/// # Invalid CLI arg.
	CliArg(String),

	/// # CLI Parsing failure.
	CliParse(&'static str),

	/// # Print Help (Not an Error).
	PrintHelp,

	/// # Print Version (Not an Error).
	PrintVersion,
}

impl Error for RipRipError {}

impl From<TocError> for RipRipError {
	#[inline]
	fn from(err: TocError) -> Self { Self::Cdtoc(err) }
}

impl From<RipRipError> for Msg {
	#[inline]
	fn from(src: RipRipError) -> Self { Self::error(src.to_string()) }
}

impl fmt::Display for RipRipError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Barcode => f.write_str("Invalid/unsupported barcode."),
			Self::Bug(s) => write!(f, "Bug: {s}."),
			Self::Internal(ctx, s) => write!(f, "{ctx}: {s}."),
			Self::C2Mode296 => f.write_str("This drive does not seem to support 296-byte C2 blocks."),
			Self::Cache => f.write_str("Unable to establish a cache directory."),
			Self::CachePath(s) => write!(f, "Invalid cache path {s}."),
			Self::CdRead => f.write_str("Read error."),
			Self::CdReadNotPermitted => f.write_str("Unable to read CD: operation not permitted."),
			Self::CdReadUnsupported => f.write_str("Unable to read CD: operation unsupported (driver)."),
			Self::Cdtoc(s) => write!(f, "{s}"),
			Self::CdText => write!(f, "Unable to decode CD-Text."),
			Self::Device(s) => write!(f, "Invalid device path {s}."),
			Self::DeviceOpen(s) =>
				if let Some(s) = s { write!(f, "Unable to open connection with {s}.") }
				else {
					f.write_str("Unable to open connection with default optical drive.")
				},
			Self::DiscMode => f.write_str("Missing or unsupported disc type."),
			Self::DriveModel => f.write_str("Invalid drive model."),
			Self::DriveRevision => f.write_str("Invalid drive revision."),
			Self::DriveVendor => f.write_str("Invalid drive vendor."),
			Self::FirstTrackNum => f.write_str("Unable to obtain the first track index."),
			Self::Isrc => f.write_str("Invalid ISRC."),
			Self::Killed => f.write_str("User abort."),
			Self::Leadout => f.write_str("Unable to obtain leadout."),
			Self::Noop => f.write_str("There's nothing to do!"),
			Self::NoTrack(n) =>
				if *n == 0 { f.write_str("There is no HTOA on this disc.") }
				else { write!(f, "There is no track #{n} on this disc.") },
			Self::NumTracks => f.write_str("Unable to obtain the track total."),
			Self::ReadOffset => f.write_str("Invalid read offset."),
			Self::RipOverflow => f.write_str("The numbers are too big for this system architecture."),
			Self::StateCorrupt(n) => write!(f, "The state data for track #{n} is corrupt; rerip this track with --no-resume to start over."),
			Self::StateSave(n) => write!(f, "Unable to save the state data for track #{n}."),
			Self::StateVersion(n) => write!(
				f,
				"Track #{n} cannot be resumed with this Rip Rip version due to internal formatting changes; temporarily revert to the previous release or use --no-resume to start over.",
			),
			Self::SubchannelDesync => f.write_str("Subchannel desync."),
			Self::TrackFormat(n) => write!(f, "Unsupported track type ({n})."),
			Self::TrackLba(n) => write!(f, "Unable to obtain LBA ({n})."),
			Self::TrackNumber(n) => write!(f, "Invalid track number ({n})."),
			Self::Write(s) => write!(f, "Unable to write to {s}."),

			Self::TestUnitNotReady(_) => Ok(()), // Internal only.
			Self::TestUnitTimeout => f.write_str("Timed out while waiting for device to become ready."),

			Self::CliArg(s) => write!(f, "Invalid CLI option: {s}"),
			Self::CliParse(s) => write!(f, "Unable to parse {s}."),

			Self::PrintHelp => f.write_str(HELP),
			Self::PrintVersion => f.write_str(concat!("Rip Rip Hooray! v", env!("CARGO_PKG_VERSION"))),
		}
	}
}
