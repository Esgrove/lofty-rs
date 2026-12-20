use lofty::config::{ParseOptions, WriteOptions};
use lofty::file::FileType;
use lofty::prelude::*;
use lofty::probe::Probe;
use lofty::tag::TagType;

use std::io::{Read, Seek};

#[test_log::test]
fn read() {
	// Here we have an AIFF file with both an ID3v2 chunk and text chunks
	let file = Probe::open("tests/files/assets/minimal/full_test.aiff")
		.unwrap()
		.options(ParseOptions::new().read_properties(false))
		.read()
		.unwrap();

	assert_eq!(file.file_type(), FileType::Aiff);

	// Verify the ID3v2 tag first
	crate::util::verify_artist(&file, TagType::Id3v2, "Foo artist", 1);

	// Now verify the text chunks
	crate::util::verify_artist(&file, TagType::AiffText, "Bar artist", 1);
}

#[test_log::test]
fn write() {
	let mut tagged_file = crate::util::read("tests/files/assets/minimal/full_test.aiff");

	assert_eq!(tagged_file.file_type(), FileType::Aiff);

	// ID3v2
	crate::util::set_artist(
		&mut tagged_file,
		TagType::Id3v2,
		"Foo artist",
		"Bar artist",
		1,
	);

	// Text chunks
	crate::util::set_artist(
		&mut tagged_file,
		TagType::AiffText,
		"Bar artist",
		"Baz artist",
		1,
	);

	// Now reread the file
	let mut file = tagged_file.into_inner();
	file.rewind().unwrap();

	let mut tagged_file = Probe::new(&mut file)
		.options(ParseOptions::new().read_properties(false))
		.guess_file_type()
		.unwrap()
		.read_bound()
		.unwrap();

	crate::util::set_artist(
		&mut tagged_file,
		TagType::Id3v2,
		"Bar artist",
		"Foo artist",
		1,
	);

	crate::util::set_artist(
		&mut tagged_file,
		TagType::AiffText,
		"Baz artist",
		"Bar artist",
		1,
	);
}

#[test_log::test]
fn growing_trailing_id3v2_updates_stream_size() {
	let mut tagged_file = crate::util::read("tests/files/assets/minimal/full_test.aiff");
	tagged_file
		.tag_mut(TagType::Id3v2)
		.unwrap()
		.set_artist("A much longer artist name".repeat(100));
	tagged_file.save(WriteOptions::default()).unwrap();

	let mut file = tagged_file.into_inner();
	let file_len = file.metadata().unwrap().len();
	file.rewind().unwrap();
	let mut header = [0; 8];
	file.read_exact(&mut header).unwrap();
	assert_eq!(
		u64::from(u32::from_be_bytes(header[4..8].try_into().unwrap())) + 8,
		file_len
	);
}

#[test_log::test]
fn remove_text_chunks() {
	crate::util::remove_tag_test(
		"tests/files/assets/minimal/full_test.aiff",
		TagType::AiffText,
	);
}

#[test_log::test]
fn remove_id3v2() {
	crate::util::remove_tag_test("tests/files/assets/minimal/full_test.aiff", TagType::Id3v2);
}

#[test_log::test]
fn read_no_properties() {
	crate::util::no_properties_test("tests/files/assets/minimal/full_test.aiff");
}

#[test_log::test]
fn read_no_tags() {
	crate::util::no_tag_test("tests/files/assets/minimal/full_test.aiff", None);
}

#[test_log::test]
fn empty_id3_chunk_skipped_644() {
	let file = Probe::open("tests/files/assets/644_empty_id3v2.aiff")
		.unwrap()
		.read()
		.unwrap();

	assert_eq!(file.file_type(), FileType::Aiff);
	assert!(file.tag(TagType::Id3v2).is_none());
}

#[test_log::test]
fn write_id3v2_with_trailing_byte() {
	use lofty::id3::v2::Id3v2Tag;
	use lofty::iff::aiff::AiffFile;

	use std::io::{Cursor, Write};

	fn chunk(fourcc: [u8; 4], content: &[u8]) -> Vec<u8> {
		let mut chunk = fourcc.to_vec();
		chunk.extend(u32::try_from(content.len()).unwrap().to_be_bytes());
		chunk.extend(content);
		if content.len() % 2 == 1 {
			chunk.push(0);
		}
		chunk
	}

	// Mono, 4 sample frames, 16 bits, 44.1 kHz
	let comm = [
		0, 1, 0, 0, 0, 4, 0, 16, 0x40, 0x0E, 0xAC, 0x44, 0, 0, 0, 0, 0, 0,
	];
	let id3 = b"ID3\x04\x00\x00\x00\x00\x00\x11TPE1\x00\x00\x00\x07\x00\x00\x00Artist";

	let mut form = b"AIFF".to_vec();
	form.extend(chunk(*b"COMM", &comm));
	form.extend(chunk(*b"SSND", &[0; 16]));
	form.extend(chunk(*b"ID3 ", id3));
	// A stray byte after the last chunk, counted in the FORM size
	form.push(0);

	let mut content = b"FORM".to_vec();
	content.extend(u32::try_from(form.len()).unwrap().to_be_bytes());
	content.extend(form);

	let mut file = tempfile::tempfile().unwrap();
	file.write_all(&content).unwrap();
	file.rewind().unwrap();

	let aiff = AiffFile::read_from(&mut file, ParseOptions::new()).unwrap();
	let mut tag: Id3v2Tag = aiff.id3v2().unwrap().clone();
	tag.set_title(String::from("Foo title"));

	file.rewind().unwrap();
	tag.save_to(&mut file, WriteOptions::default()).unwrap();

	file.rewind().unwrap();
	let mut written = Vec::new();
	file.read_to_end(&mut written).unwrap();

	let aiff = AiffFile::read_from(&mut Cursor::new(&written), ParseOptions::new()).unwrap();
	let tag = aiff.id3v2().unwrap();
	assert_eq!(tag.artist().as_deref(), Some("Artist"));
	assert_eq!(tag.title().as_deref(), Some("Foo title"));

	// The FORM size still covers the whole file
	let form_size = u32::from_be_bytes(written[4..8].try_into().unwrap());
	assert_eq!(u64::from(form_size) + 8, written.len() as u64);
}
