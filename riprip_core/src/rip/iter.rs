/*!
# Rip Rip Hooray: Read Iterator
*/

use crate::{
	RipRipError,
	RipSample,
};
use std::{
	iter::{
		FusedIterator,
		Rev,
	},
	range::legacy::Range,
	slice::IterMut,
};



/// # Samples Per Sector.
const SAMPLES_PER_SECTOR: usize = crate::SAMPLES_PER_SECTOR as usize;



#[derive(Debug)]
/// # Offset Rip Iterator.
///
/// This iterator yields the sector LSNs to read from, and the mutable sector
/// slices (offset-adjusted) to write back to.
///
/// This will usually be slightly shorter than the full, padded rip range for
/// the track, as the offset will likely prevent reading and/or writing all the
/// way up to both edges.
///
/// Depending on the settings, it might run start to end, or end to start, but
/// either way ultimately yields the same data.
pub(super) struct OffsetRipIter<'a> {
	/// # Reader.
	read: EitherIter<Range<i32>>,

	/// # Writer.
	write: EitherIter<IterMut<'a, [RipSample; SAMPLES_PER_SECTOR]>>,
}

impl<'a> OffsetRipIter<'a> {
	/// # New.
	///
	/// Start up a new iterator given the range, slice, and direction.
	///
	/// ## Errors.
	///
	/// This method contains a lot of pseudo-assertions that will trigger an
	/// error if there's a bug, but since that shouldn't ever happen, it should
	/// be fine. ;)
	pub(super) fn new(lsn: Range<i32>, slice: &'a mut [RipSample], backwards: bool)
	-> Result<Self, RipRipError> {
		// Get the read part going first.
		let read = EitherIter::new(lsn, backwards);

		// Now the write part.
		let (chunks, rem) = slice.as_chunks_mut::<SAMPLES_PER_SECTOR>();
		if ! rem.is_empty() {
			std::hint::cold_path();
			return Err(RipRipError::Bug("OffsetRipIter slice length not sector-aligned!"));
		}
		let write = EitherIter::new(chunks.iter_mut(), backwards);

		// We're good if the lengths match.
		if write.len() == read.len() { Ok(Self { read, write }) }
		// Otherwise it's a bug.
		else {
			Err(RipRipError::Bug("OffsetRipIter lsn and slice have different lengths!"))
		}
	}
}

impl<'a> Iterator for OffsetRipIter<'a> {
	type Item = (i32, &'a mut [RipSample; SAMPLES_PER_SECTOR]);

	fn next(&mut self) -> Option<Self::Item> {
		let a = self.read.next()?;
		let b = self.write.next()?;
		Some((a, b))
	}

	fn size_hint(&self) -> (usize, Option<usize>) {
		let len = self.len();
		(len, Some(len))
	}
}

impl ExactSizeIterator for OffsetRipIter<'_> {
	fn len(&self) -> usize { self.read.len() }
}

impl std::iter::FusedIterator for OffsetRipIter<'_> {}



#[derive(Debug)]
/// # Forwards/Backwards Iterator.
///
/// This enum exists solely to allow us to hold both forward- and backward-
/// traversing copies of an iterator.
///
/// All iteration duties are simply passed through to the underlying variant.
enum EitherIter<I> {
	/// # Forward.
	Forward(I),

	/// # Backward.
	Backward(Rev<I>),
}

impl<I: DoubleEndedIterator + ExactSizeIterator> EitherIter<I> {
	/// # New Instance.
	fn new(iter: I, backwards: bool) -> Self {
		if backwards { Self::Backward(iter.rev()) }
		else { Self::Forward(iter) }
	}
}

impl<I: DoubleEndedIterator + ExactSizeIterator> Iterator for EitherIter<I> {
	type Item = <I as Iterator>::Item;

	#[inline]
	fn next(&mut self) -> Option<Self::Item> {
		match self {
			Self::Forward(i) => i.next(),
			Self::Backward(i) => i.next(),
		}
	}

	#[inline]
	fn size_hint(&self) -> (usize, Option<usize>) {
		let len = self.len();
		(len, Some(len))
	}
}

impl<I: DoubleEndedIterator + ExactSizeIterator> ExactSizeIterator for EitherIter<I> {
	#[inline]
	fn len(&self) -> usize {
		match self {
			Self::Forward(i) => i.len(),
			Self::Backward(i) => i.len(),
		}
	}
}

impl<I: DoubleEndedIterator + ExactSizeIterator + FusedIterator> FusedIterator for EitherIter<I> {}



#[cfg(test)]
mod test {
	use super::*;

	#[test]
	fn t_either_iter() {
		let a: Vec<i32> = EitherIter::new(5..100, false).collect();
		let mut b: Vec<i32> = EitherIter::new(5..100, true).collect();
		assert_ne!(a, b, "Sets should be in the opposite order!");
		assert!(! a.contains(&100), "The range is supposed to be exclusive.");
		b.reverse();
		assert_eq!(a, b, "Sets should match after reversing one of them!");
	}
}
