use super::frame::read::ParsedFrame;
use super::header::Id3v2Header;
use super::tag::Id3v2Tag;
use crate::config::{ParseOptions, ParsingMode};
use crate::id3::v2::error::{FrameParseError, Id3v2ParseError};
use crate::id3::v2::util::synchsafe::{SynchsafeInteger, UnsynchronizedStream};
use crate::id3::v2::{
	Frame, FrameId, FrameList, Id3v2TagFlags, Id3v2Version, TextInformationFrame, TimestampFrame,
};

use std::borrow::Cow;
use std::io::Read;

pub(crate) fn parse_id3v2<R>(
	bytes: &mut R,
	header: Id3v2Header,
	parse_options: ParseOptions,
) -> Result<Id3v2Tag, Id3v2ParseError>
where
	R: Read,
{
	log::debug!(
		"Parsing ID3v2 tag, size: {}, version: {:?}",
		header.size,
		header.version
	);

	let mut tag_bytes = bytes.take(u64::from(header.size - header.extended_size));

	// Prior to Id3v2.4, the tag-wide `unsynchronization` flag implied that unsynchronization was applied
	// to the *entire* content of the tag following the header, since there was no frame-level flag.
	// 2.4 added the `unsynchronization` flag to frame headers and made the tag-level flag equivalent to
	// setting flag on every frame.
	let mut ret;
	if header.flags.unsynchronisation && header.version < Id3v2Version::V4 {
		// Unsynchronize the entire tag
		let mut unsynchronized_reader = UnsynchronizedStream::new(tag_bytes);
		ret = read_all_frames_into_tag(&mut unsynchronized_reader, header, parse_options)?;

		// Get the `Take` back from the `UnsynchronizedStream`
		tag_bytes = unsynchronized_reader.into_inner();
	} else if header.version == Id3v2Version::V4
		&& parse_options.parsing_mode != ParsingMode::Strict
	{
		let mut content = Vec::new();
		tag_bytes.read_to_end(&mut content)?;
		repair_plain_frame_sizes(&mut content);
		ret = read_all_frames_into_tag(&mut content.as_slice(), header, parse_options)?;
	} else {
		ret = read_all_frames_into_tag(&mut tag_bytes, header, parse_options)?;
	}

	// Throw away the rest of the tag (padding, bad frames)
	std::io::copy(&mut tag_bytes, &mut std::io::sink())?;

	// Construct TDRC frame from TYER, TDAT, and TIME frames
	if parse_options.implicit_conversions && header.version == Id3v2Version::V3 {
		construct_tdrc_from_v3(&mut ret, parse_options.parsing_mode)?;
	}

	Ok(ret)
}

/// Rewrite the plain frame sizes of an ID3v2.4 tag as synchsafe integers
///
/// Old versions of iTunes wrote ID3v2.4 tags with the plain sizes of ID3v2.3.
/// Both kinds are equal below 128. A larger size is only considered plain when a frame, the padding,
/// or the end of the tag follows the plain size, and nothing of the sort follows the synchsafe one.
fn repair_plain_frame_sizes(content: &mut [u8]) {
	const HEADER_LEN: usize = 10;

	let ends_frame = |content: &[u8], position: usize| {
		let Some(rest) = content.get(position..) else {
			return false;
		};

		match rest.first_chunk::<4>() {
			Some(id) if id[0] != 0 => id
				.iter()
				.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()),
			_ => rest.iter().all(|byte| *byte == 0),
		}
	};

	let mut position = 0;
	while let Some(header) = content
		.get(position..)
		.and_then(|rest| rest.first_chunk::<HEADER_LEN>())
	{
		if header[0] == 0 {
			break;
		}

		let plain = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
		let is_synchsafe = plain & 0x8080_8080 == 0;
		let content_start = position + HEADER_LEN;

		let mut size = plain.unsynch();
		if plain > 127
			&& !(is_synchsafe && ends_frame(content, content_start + size as usize))
			&& ends_frame(content, content_start.saturating_add(plain as usize))
			&& let Ok(synchsafe) = plain.synch()
		{
			log::warn!("Found a plain frame size in an ID3v2.4 tag, treating it as synchsafe");
			content[position + 4..position + 8].copy_from_slice(&synchsafe.to_be_bytes());
			size = plain;
		}

		position = content_start + size as usize;
	}
}

fn construct_tdrc_from_v3(
	tag: &mut Id3v2Tag,
	parse_mode: ParsingMode,
) -> Result<(), FrameParseError> {
	const TYER: FrameId<'_> = FrameId::Valid(Cow::Borrowed("TYER"));
	const TDRC: FrameId<'_> = FrameId::Valid(Cow::Borrowed("TDRC"));
	const TDAT: FrameId<'_> = FrameId::Valid(Cow::Borrowed("TDAT"));
	const TIME: FrameId<'_> = FrameId::Valid(Cow::Borrowed("TIME"));

	// Our TYER frame gets converted to TDRC earlier
	let Some(year_frame) = tag.remove(&TDRC).next() else {
		return Ok(());
	};

	let Frame::Timestamp(year_frame) = year_frame else {
		log::warn!("TYER frame is not a timestamp frame, retaining.");
		tag.insert(year_frame);
		return Ok(());
	};

	if year_frame.timestamp.month.is_some() {
		// This is not a spec-compliant TYER frame
		//
		// Some encoders write a full date in the TYER frame: <https://github.com/Serial-ATA/lofty-rs/issues/794>
		//
		// Even in that case, we'll still allow the `TDAT` and `TIME` frames to overwrite the timestamp.
		if parse_mode == ParsingMode::Strict {
			return Err(FrameParseError::message(
				Some(TYER),
				"invalid year frame, likely contains a full timestamp",
			));
		}

		log::warn!("invalid `TYER` frame, the date may not be correct");
	}

	let mut tdrc = year_frame.timestamp;

	let mut date_used = false;
	let mut time_used = false;
	'build: {
		let Some(date) = tag.get_text(&TDAT) else {
			break 'build;
		};

		if date.len() != 4 || !date.chars().all(|c| c.is_ascii_digit()) {
			log::warn!("Invalid TDAT frame, retaining.");
			break 'build;
		}

		let (Ok(day), Ok(month)) = (date[..2].parse::<u8>(), date[2..].parse::<u8>()) else {
			log::warn!("Invalid TDAT frame, retaining.");
			break 'build;
		};

		tdrc.month = Some(month);
		tdrc.day = Some(day);
		date_used = true;

		let Some(time) = tag.get_text(&TIME) else {
			break 'build;
		};

		if time.len() != 4 || !time.chars().all(|c| c.is_ascii_digit()) {
			log::warn!("Invalid TIME frame, retaining.");
			break 'build;
		}

		let (Ok(hour), Ok(minute)) = (time[..2].parse::<u8>(), time[2..].parse::<u8>()) else {
			log::warn!("Invalid TIME frame, retaining.");
			break 'build;
		};

		tdrc.hour = Some(hour);
		tdrc.minute = Some(minute);
		time_used = true;
	}

	// A `TDAT` frame with a swapped day and month makes an impossible date, which can only be kept as text
	tag.insert(if tdrc.verify().is_ok() {
		Frame::Timestamp(TimestampFrame::new(TDRC, year_frame.encoding, tdrc))
	} else {
		Frame::Text(TextInformationFrame::new(
			TDRC,
			year_frame.encoding,
			tdrc.to_string(),
		))
	});

	if date_used {
		let _ = tag.remove(&TDAT);
	}

	if time_used {
		let _ = tag.remove(&TIME);
	}

	Ok(())
}

pub(super) fn read_all_frames_into_tag<R>(
	reader: &mut R,
	header: Id3v2Header,
	parse_options: ParseOptions,
) -> Result<Id3v2Tag, FrameParseError>
where
	R: Read,
{
	let mut tag = Id3v2Tag::default();
	tag.original_version = header.version;
	tag.set_flags(header.flags);
	tag.frames = read_all_frames_into_list(reader, header.version, header.flags, parse_options)?;

	Ok(tag)
}

pub(super) fn read_all_frames_into_list(
	reader: &mut dyn Read,
	version: Id3v2Version,
	flags: Id3v2TagFlags,
	parse_options: ParseOptions,
) -> Result<FrameList<'static>, FrameParseError> {
	let mut list = FrameList::default();

	loop {
		match ParsedFrame::read(reader, version, flags, parse_options)? {
			ParsedFrame::Next(frame) => {
				let frame_value_is_empty = frame.is_empty();
				if let Some(replaced_frame) = list.insert(frame) {
					// Duplicate frames are not allowed. But if this occurs we try
					// to keep the frame with the non-empty content. Superfluous,
					// duplicate frames that follow the first frame are often empty.
					if frame_value_is_empty == Some(true)
						&& replaced_frame.is_empty() == Some(false)
					{
						log::warn!(
							"Restoring non-empty frame with ID \"{id}\" that has been replaced by \
							 an empty frame with the same ID",
							id = replaced_frame.id()
						);
						drop(list.insert(replaced_frame));
					} else {
						log::warn!(
							"Replaced frame with ID \"{id}\" by a frame with the same ID",
							id = replaced_frame.id()
						);
					}
				}
			},
			// No frame content found or ignored due to errors, but we can expect more frames
			ParsedFrame::Skip => {},
			// No frame content found, and we can expect there are no more frames
			ParsedFrame::Eof => break,
		}
	}

	Ok(list)
}

#[cfg(test)]
mod tests {
	use super::parse_id3v2;
	use crate::config::ParseOptions;
	use crate::tag::items::Timestamp;

	#[test_log::test]
	fn zero_size_id3v2() {
		use crate::config::ParsingMode;
		use crate::id3::v2::header::Id3v2Header;

		use std::io::Cursor;

		let parse_options = ParseOptions::new().parsing_mode(ParsingMode::Strict);
		let mut f = Cursor::new(std::fs::read("tests/tags/assets/id3v2/zero.id3v2").unwrap());
		let header = Id3v2Header::parse(&mut f, parse_options).unwrap();
		assert!(parse_id3v2(&mut f, header, parse_options).is_ok());
	}

	#[test_log::test]
	fn bad_frame_id_relaxed_id3v2() {
		use crate::config::ParsingMode;
		use crate::id3::v2::header::Id3v2Header;
		use crate::prelude::*;

		use std::io::Cursor;

		// Contains a frame with a "+" in the ID, which is invalid.
		// All other frames in the tag are valid, however.
		let parse_options = ParseOptions::new().parsing_mode(ParsingMode::Relaxed);
		let mut f = Cursor::new(
			std::fs::read("tests/tags/assets/id3v2/bad_frame_otherwise_valid.id3v24").unwrap(),
		);
		let header = Id3v2Header::parse(&mut f, parse_options).unwrap();
		let id3v2 = parse_id3v2(&mut f, header, parse_options);
		assert!(id3v2.is_ok());

		let id3v2 = id3v2.unwrap();

		// There are 6 valid frames and 1 invalid frame
		assert_eq!(id3v2.len(), 6);

		assert_eq!(id3v2.title().as_deref(), Some("Foo title"));
		assert_eq!(id3v2.artist().as_deref(), Some("Bar artist"));
		assert_eq!(id3v2.comment().as_deref(), Some("Qux comment"));
		assert_eq!(
			id3v2.date(),
			Some(Timestamp {
				year: 1984,
				..Default::default()
			})
		);
		assert_eq!(id3v2.track(), Some(1));
		assert_eq!(id3v2.genre().as_deref(), Some("Classical"));
	}

	#[test_log::test]
	fn plain_frame_sizes_in_v4() {
		use crate::config::ParsingMode;
		use crate::id3::v2::FrameId;
		use crate::id3::v2::header::Id3v2Header;
		use crate::id3::v2::util::synchsafe::SynchsafeInteger;
		use crate::prelude::*;

		use std::borrow::Cow;
		use std::io::Cursor;

		let parse = |bodies: [&[u8]; 3], plain: bool, padding: usize, parsing_mode| {
			let mut content = Vec::new();
			for (id, body) in [b"TIT2", b"TPE1", b"TALB"].into_iter().zip(bodies) {
				let size = u32::try_from(body.len()).unwrap();
				content.extend(id);
				content.extend(if plain { size } else { size.synch().unwrap() }.to_be_bytes());
				content.extend([0, 0]);
				content.extend(body);
			}
			content.resize(content.len() + padding, 0);

			let mut tag = b"ID3\x04\x00\x00".to_vec();
			let size = u32::try_from(content.len()).unwrap();
			tag.extend(size.synch().unwrap().to_be_bytes());
			tag.extend(content);

			let parse_options = ParseOptions::new().parsing_mode(parsing_mode);
			let mut reader = Cursor::new(tag);
			let header = Id3v2Header::parse(&mut reader, parse_options).unwrap();
			parse_id3v2(&mut reader, header, parse_options)
		};

		let text = |len: usize| [b"\x03".as_slice(), &vec![b'a'; len]].concat();
		// Sizes with and without the high bit of a byte, around the lengths where both kinds differ
		for len in [1, 126, 127, 199, 255, 256, 300, 16_383, 16_384, 40_000] {
			let (long, short) = (text(len), text(5));
			for bodies in [
				[&*long, &*short, &*long],
				[&*short, &*long, &*short],
				[&*long, &*long, &*long],
			] {
				for (plain, padding) in [(false, 0), (false, 64), (true, 0), (true, 64)] {
					for parsing_mode in [ParsingMode::BestAttempt, ParsingMode::Relaxed] {
						let tag = parse(bodies, plain, padding, parsing_mode).unwrap();
						assert_eq!(tag.len(), 3, "{len} {plain}");
						for (id, body) in ["TIT2", "TPE1", "TALB"].into_iter().zip(bodies) {
							let value = tag.get_text(&FrameId::Valid(Cow::Borrowed(id)));
							assert_eq!(value.map(str::len), Some(body.len() - 1), "{len} {plain}");
						}
					}
				}
			}
		}

		// Strict mode reads the sizes as they are
		let (long, short) = (text(255), text(5));
		let tag = parse([&long, &short, &long], true, 0, ParsingMode::Strict);
		assert!(tag.is_err() || tag.unwrap().artist().is_none());
	}

	/// An ID3v2.3 frame without flags.
	fn v3_frame(id: [u8; 4], body: &[u8]) -> Vec<u8> {
		let mut frame = id.to_vec();
		frame.extend(u32::try_from(body.len()).unwrap().to_be_bytes());
		frame.extend([0, 0]);
		frame.extend(body);
		frame
	}

	/// Parse an ID3v2.3 tag made of the given frames.
	fn parse_v3_frames(
		frames: &[Vec<u8>],
		parse_options: ParseOptions,
	) -> Result<crate::id3::v2::Id3v2Tag, crate::id3::v2::error::Id3v2ParseError> {
		use crate::id3::v2::header::Id3v2Header;

		use std::io::Cursor;

		let body = frames.concat();
		let mut tag = b"ID3\x03\x00\x00".to_vec();
		tag.extend([21, 14, 7, 0].map(|shift| ((body.len() >> shift) & 0x7F) as u8));
		tag.extend(body);

		let mut reader = Cursor::new(tag);
		let header = Id3v2Header::parse(&mut reader, parse_options).unwrap();
		parse_id3v2(&mut reader, header, parse_options)
	}

	#[test_log::test]
	fn url_frame_starting_with_null() {
		use crate::config::ParsingMode;
		use crate::prelude::*;

		// The URL parser stops at the leading null, the frames after it still have to be found
		let frames = [
			v3_frame(*b"WOAR", b"\0https://example.com"),
			v3_frame(*b"TPE1", b"\0Bar artist"),
			v3_frame(*b"TIT2", b"\0Foo title"),
		];

		for parsing_mode in [
			ParsingMode::Strict,
			ParsingMode::BestAttempt,
			ParsingMode::Relaxed,
		] {
			let parse_options = ParseOptions::new().parsing_mode(parsing_mode);
			let id3v2 = parse_v3_frames(&frames, parse_options).unwrap();

			assert_eq!(id3v2.artist().as_deref(), Some("Bar artist"));
			assert_eq!(id3v2.title().as_deref(), Some("Foo title"));
		}
	}

	#[test_log::test]
	fn malformed_frame_otherwise_valid() {
		use crate::config::ParsingMode;
		use crate::prelude::*;

		let malformed_frames = [
			// Unknown text encoding
			v3_frame(*b"COMM", b"\x07engbroken\0comment"),
			// A date in an unknown text encoding
			v3_frame(*b"TDRL", b"\x072021"),
			// Invalid channel type
			v3_frame(*b"RVA2", b"\0\x10\0\0\0\0\0\0\0\0"),
		];

		for malformed_frame in malformed_frames {
			let frames = [
				v3_frame(*b"TPE1", b"\0Bar artist"),
				malformed_frame,
				v3_frame(*b"TIT2", b"\0Foo title"),
			];

			let strict = ParseOptions::new().parsing_mode(ParsingMode::Strict);
			assert!(parse_v3_frames(&frames, strict).is_err());

			// Only the malformed frame is discarded
			for parsing_mode in [ParsingMode::BestAttempt, ParsingMode::Relaxed] {
				let parse_options = ParseOptions::new().parsing_mode(parsing_mode);
				let id3v2 = parse_v3_frames(&frames, parse_options).unwrap();

				assert_eq!(id3v2.len(), 2);
				assert_eq!(id3v2.artist().as_deref(), Some("Bar artist"));
				assert_eq!(id3v2.title().as_deref(), Some("Foo title"));
			}
		}
	}

	#[test_log::test]
	fn frame_inside_the_unread_rest_of_a_comment() {
		use crate::config::ParsingMode;
		use crate::prelude::*;

		// The UTF-16 comment text ends at its terminator, and the rest of the frame holds the
		// bytes of a whole frame, which must not be read as a frame of the tag
		let mut comment = b"\x01eng\xFE\xFF\0\0\0c\0\0".to_vec();
		comment.extend(v3_frame(*b"TIT2", b"\0Hidden title"));
		let frames = [
			v3_frame(*b"TIT2", b"\0Foo title"),
			v3_frame(*b"COMM", &comment),
			v3_frame(*b"TPE1", b"\0Bar artist"),
		];

		for parsing_mode in [
			ParsingMode::Strict,
			ParsingMode::BestAttempt,
			ParsingMode::Relaxed,
		] {
			let parse_options = ParseOptions::new().parsing_mode(parsing_mode);
			let id3v2 = parse_v3_frames(&frames, parse_options).unwrap();

			assert_eq!(id3v2.len(), 3);
			assert_eq!(id3v2.title().as_deref(), Some("Foo title"));
			assert_eq!(id3v2.comment().as_deref(), Some("c"));
			assert_eq!(id3v2.artist().as_deref(), Some("Bar artist"));
		}
	}
}
