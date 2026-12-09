//! House compat shim: the `zstd` 0.13 API, served by rusty_zstd.
//!
//! Exists only so that `[patch.crates-io] zstd = { git = ..., tag = ... }` can
//! swap rusty_zstd in under crates that depend on `zstd ^0.13`, taking
//! `zstd-safe` and `zstd-sys` (C) out of the graph. It is never published.
//!
//! The surface is what the arrow ecosystem calls (parquet 58, arrow-ipc 58),
//! plus the obvious neighbours:
//!
//! * [`bulk::Compressor`] / [`bulk::Decompressor`], including
//!   `decompress(data, capacity)` refusing to grow past `capacity`;
//! * [`Encoder`] / [`Decoder`] over `std::io` (also as `stream::write` /
//!   `stream::read`), [`encode_all`], [`decode_all`];
//! * [`DEFAULT_COMPRESSION_LEVEL`], [`compression_level_range`];
//! * [`zstd_safe::get_frame_content_size`].
//!
//! Not provided: `stream::raw` (the `Operation` trait async-compression
//! drives), `dict` (training: use `rusty_zstd::train`), and the advanced
//! parameter setters. A dependent that needs them fails to compile, loudly.
//!
//! Semantics follow libzstd's library defaults, not the CLI's: no content
//! checksum, the content size written in one-shot frames, level 0 meaning the
//! default (3). Levels outside rusty_zstd's -7..=22 are clamped, as libzstd
//! clamps outside its own range.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::marker::PhantomData;

pub use rusty_zstd;

/// libzstd's `ZSTD_CLEVEL_DEFAULT`.
pub const DEFAULT_COMPRESSION_LEVEL: i32 = 3;

/// The levels rusty_zstd accepts. Levels outside are clamped into it.
pub fn compression_level_range() -> std::ops::RangeInclusive<i32> {
    rusty_zstd::MIN_CLEVEL..=rusty_zstd::MAX_CLEVEL
}

fn clamp_level(level: i32) -> i32 {
    level.clamp(rusty_zstd::MIN_CLEVEL, rusty_zstd::MAX_CLEVEL)
}

fn opts(level: i32, checksum: bool) -> rusty_zstd::CompressOptions {
    rusty_zstd::CompressOptions {
        level: clamp_level(level),
        checksum,
    }
}

fn io_err(e: rusty_zstd::Error) -> io::Error {
    io::Error::other(e)
}

fn dictionary(bytes: &[u8]) -> io::Result<rusty_zstd::Dictionary> {
    rusty_zstd::Dictionary::from_bytes(bytes).map_err(io_err)
}

/// Compress all of `source` into a single frame (`zstd::encode_all`).
pub fn encode_all<R: Read>(mut source: R, level: i32) -> io::Result<Vec<u8>> {
    let mut input = Vec::new();
    source.read_to_end(&mut input)?;
    rusty_zstd::compress_with(&input, opts(level, false)).map_err(io_err)
}

/// Decompress every frame in `source` (`zstd::decode_all`).
pub fn decode_all<R: Read>(mut source: R) -> io::Result<Vec<u8>> {
    let mut input = Vec::new();
    source.read_to_end(&mut input)?;
    rusty_zstd::decompress(&input).map_err(io_err)
}

/// `zstd::zstd_safe`: the few free functions dependents reach through it.
pub mod zstd_safe {
    /// libzstd's `ZSTD_CLEVEL_DEFAULT`.
    pub const CLEVEL_DEFAULT: i32 = super::DEFAULT_COMPRESSION_LEVEL;

    /// The frame header was malformed or truncated.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ContentSizeError;

    impl core::fmt::Display for ContentSizeError {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("could not get content size")
        }
    }

    impl std::error::Error for ContentSizeError {}

    /// `ZSTD_getFrameContentSize`: `Ok(None)` when the frame does not record
    /// its size, an error when the header cannot be parsed.
    pub fn get_frame_content_size(src: &[u8]) -> Result<Option<u64>, ContentSizeError> {
        rusty_zstd::content_size(src).map_err(|_| ContentSizeError)
    }

    /// The lowest level rusty_zstd accepts.
    pub fn min_c_level() -> i32 {
        rusty_zstd::MIN_CLEVEL
    }

    /// The highest level rusty_zstd accepts.
    pub fn max_c_level() -> i32 {
        rusty_zstd::MAX_CLEVEL
    }

    /// `ZSTD_compressBound`.
    pub fn compress_bound(src_size: usize) -> usize {
        rusty_zstd::compress_bound(src_size)
    }

    /// A destination `compress_to_buffer` / `decompress_to_buffer` can fill:
    /// a slice is filled from its start, a `Vec` is appended to within its
    /// spare capacity (it does not grow), as upstream's `WriteBuf` behaves.
    pub trait WriteBuf {
        /// Store `data`, or fail without storing anything.
        fn put(&mut self, data: &[u8]) -> std::io::Result<usize>;
    }

    fn too_small() -> std::io::Error {
        std::io::Error::other("Destination buffer is too small")
    }

    impl WriteBuf for [u8] {
        fn put(&mut self, data: &[u8]) -> std::io::Result<usize> {
            let dst = self.get_mut(..data.len()).ok_or_else(too_small)?;
            dst.copy_from_slice(data);
            Ok(data.len())
        }
    }

    impl WriteBuf for Vec<u8> {
        fn put(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if self.capacity() - self.len() < data.len() {
                return Err(too_small());
            }
            self.extend_from_slice(data);
            Ok(data.len())
        }
    }
}

/// `zstd::bulk`: whole-buffer compression with a reusable context.
pub mod bulk {
    use super::{dictionary, io_err, opts, zstd_safe::WriteBuf};
    use std::io;
    use std::marker::PhantomData;

    /// `zstd::bulk::compress`.
    pub fn compress(data: &[u8], level: i32) -> io::Result<Vec<u8>> {
        Compressor::new(level)?.compress(data)
    }

    /// `zstd::bulk::decompress`.
    pub fn decompress(data: &[u8], capacity: usize) -> io::Result<Vec<u8>> {
        Decompressor::new()?.decompress(data, capacity)
    }

    /// `zstd::bulk::Compressor`.
    pub struct Compressor<'a> {
        level: i32,
        checksum: bool,
        dict: Option<rusty_zstd::Dictionary>,
        _dict: PhantomData<&'a [u8]>,
    }

    impl Compressor<'static> {
        /// A compressor at `level` (0 = default).
        pub fn new(level: i32) -> io::Result<Self> {
            Ok(Self {
                level,
                checksum: false,
                dict: None,
                _dict: PhantomData,
            })
        }

        /// A compressor using `dictionary` (a trained dictionary or raw content).
        pub fn with_dictionary(level: i32, dictionary_bytes: &[u8]) -> io::Result<Self> {
            Ok(Self {
                level,
                checksum: false,
                dict: Some(dictionary(dictionary_bytes)?),
                _dict: PhantomData,
            })
        }
    }

    impl<'a> Compressor<'a> {
        /// Change the level for later frames.
        pub fn set_compression_level(&mut self, level: i32) -> io::Result<()> {
            self.level = level;
            Ok(())
        }

        /// Replace the dictionary.
        pub fn set_dictionary(&mut self, level: i32, dictionary_bytes: &[u8]) -> io::Result<()> {
            self.level = level;
            self.dict = Some(dictionary(dictionary_bytes)?);
            Ok(())
        }

        /// Write the XXH64 content checksum (off by default, as libzstd).
        pub fn include_checksum(&mut self, include: bool) -> io::Result<()> {
            self.checksum = include;
            Ok(())
        }

        /// Compress `data` into one frame.
        pub fn compress(&mut self, data: &[u8]) -> io::Result<Vec<u8>> {
            let o = opts(self.level, self.checksum);
            match &self.dict {
                Some(d) => rusty_zstd::compress_using_dict_with(data, d, o, true),
                None => rusty_zstd::compress_with(data, o),
            }
            .map_err(io_err)
        }

        /// Compress `source` into `destination`; returns the bytes written.
        pub fn compress_to_buffer<C: WriteBuf + ?Sized>(
            &mut self,
            source: &[u8],
            destination: &mut C,
        ) -> io::Result<usize> {
            let frame = self.compress(source)?;
            destination.put(&frame)
        }
    }

    /// `zstd::bulk::Decompressor`.
    pub struct Decompressor<'a> {
        dict: Option<rusty_zstd::Dictionary>,
        _dict: PhantomData<&'a [u8]>,
    }

    impl Decompressor<'static> {
        /// A decompressor.
        pub fn new() -> io::Result<Self> {
            Ok(Self {
                dict: None,
                _dict: PhantomData,
            })
        }

        /// A decompressor using `dictionary`.
        pub fn with_dictionary(dictionary_bytes: &[u8]) -> io::Result<Self> {
            Ok(Self {
                dict: Some(dictionary(dictionary_bytes)?),
                _dict: PhantomData,
            })
        }
    }

    impl<'a> Decompressor<'a> {
        /// Replace the dictionary.
        pub fn set_dictionary(&mut self, dictionary_bytes: &[u8]) -> io::Result<()> {
            self.dict = Some(dictionary(dictionary_bytes)?);
            Ok(())
        }

        /// Decompress every frame in `data`, refusing to produce more than
        /// `capacity` bytes (libzstd fails with "Destination buffer is too
        /// small" there).
        pub fn decompress(&mut self, data: &[u8], capacity: usize) -> io::Result<Vec<u8>> {
            let o = rusty_zstd::DecompressOptions::default();
            match &self.dict {
                None => rusty_zstd::decompress_with_limit(data, o, capacity).map_err(io_err),
                Some(d) => {
                    let out = rusty_zstd::decompress_using_dict_with(data, d, o).map_err(io_err)?;
                    if out.len() > capacity {
                        return Err(io::Error::other("Destination buffer is too small"));
                    }
                    Ok(out)
                }
            }
        }

        /// Decompress `source` into `destination`; returns the bytes written.
        pub fn decompress_to_buffer<C: WriteBuf + ?Sized>(
            &mut self,
            source: &[u8],
            destination: &mut C,
        ) -> io::Result<usize> {
            let out = self.decompress(source, usize::MAX)?;
            destination.put(&out)
        }

        /// No bound is known without decompressing (upstream needs
        /// `experimental` for one, too).
        pub fn upper_bound(_data: &[u8]) -> Option<usize> {
            None
        }
    }
}

/// `zstd::stream`: `std::io` adapters.
pub mod stream {
    pub use super::{decode_all, encode_all};

    /// `zstd::stream::read`.
    pub mod read {
        pub use super::super::Decoder;
    }

    /// `zstd::stream::write`.
    pub mod write {
        pub use super::super::{AutoFinishEncoder, Encoder};
    }
}

const STREAM_BUF: usize = 128 << 10;

/// `zstd::Encoder` (`zstd::stream::write::Encoder`): compresses everything
/// written to it into `writer`. Call [`Encoder::finish`] to end the frame.
pub struct Encoder<'a, W: Write> {
    writer: W,
    cctx: rusty_zstd::Compressor,
    buf: Vec<u8>,
    _dict: PhantomData<&'a [u8]>,
}

impl<W: Write> Encoder<'static, W> {
    /// An encoder at `level` (0 = default) writing into `writer`.
    pub fn new(writer: W, level: i32) -> io::Result<Self> {
        let cctx =
            rusty_zstd::Compressor::with_options(opts(level, false), None).map_err(io_err)?;
        Ok(Self {
            writer,
            cctx,
            buf: vec![0; STREAM_BUF],
            _dict: PhantomData,
        })
    }

    /// An encoder using `dictionary`.
    pub fn with_dictionary(writer: W, level: i32, dictionary_bytes: &[u8]) -> io::Result<Self> {
        let mut e = Self::new(writer, level)?;
        e.cctx
            .set_dictionary(&dictionary(dictionary_bytes)?)
            .map_err(io_err)?;
        Ok(e)
    }
}

impl<'a, W: Write> Encoder<'a, W> {
    /// Accepted for compatibility; rusty_zstd's one-thread stream is used.
    pub fn multithread(&mut self, _n_workers: u32) -> io::Result<()> {
        Ok(())
    }

    /// Promise the total input size, written into the frame header.
    pub fn set_pledged_src_size(&mut self, size: Option<u64>) -> io::Result<()> {
        if let Some(n) = size {
            self.cctx.set_pledged_src_size(n);
        }
        Ok(())
    }

    /// Accepted for compatibility: the checksum flag is fixed when the
    /// encoder is built (off, libzstd's default).
    pub fn include_checksum(&mut self, _include: bool) -> io::Result<()> {
        Ok(())
    }

    /// The inner writer.
    pub fn get_ref(&self) -> &W {
        &self.writer
    }

    /// The inner writer. Writing to it directly corrupts the stream.
    pub fn get_mut(&mut self) -> &mut W {
        &mut self.writer
    }

    /// Finish the frame on drop, ignoring errors.
    pub fn auto_finish(self) -> AutoFinishEncoder<'a, W> {
        AutoFinishEncoder {
            encoder: Some(self),
        }
    }

    fn pump(&mut self, mut input: &[u8], flush: rusty_zstd::Flush) -> io::Result<()> {
        loop {
            let st = self
                .cctx
                .stream(input, &mut self.buf, flush)
                .map_err(io_err)?;
            self.writer.write_all(&self.buf[..st.output_produced])?;
            input = &input[st.input_consumed..];
            let drained = st.output_produced < self.buf.len();
            match flush {
                rusty_zstd::Flush::Continue if input.is_empty() => return Ok(()),
                rusty_zstd::Flush::Flush if input.is_empty() && drained => return Ok(()),
                rusty_zstd::Flush::End if st.done && drained => return Ok(()),
                _ => {}
            }
        }
    }

    /// End the frame and return the inner writer.
    pub fn finish(mut self) -> io::Result<W> {
        self.pump(&[], rusty_zstd::Flush::End)?;
        self.writer.flush()?;
        Ok(self.writer)
    }
}

impl<W: Write> Write for Encoder<'_, W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.pump(data, rusty_zstd::Flush::Continue)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.pump(&[], rusty_zstd::Flush::Flush)?;
        self.writer.flush()
    }
}

/// An [`Encoder`] that ends its frame when dropped.
pub struct AutoFinishEncoder<'a, W: Write> {
    encoder: Option<Encoder<'a, W>>,
}

impl<W: Write> Write for AutoFinishEncoder<'_, W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        match self.encoder.as_mut() {
            Some(e) => e.write(data),
            None => Ok(0),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.encoder.as_mut() {
            Some(e) => e.flush(),
            None => Ok(()),
        }
    }
}

impl<W: Write> Drop for AutoFinishEncoder<'_, W> {
    fn drop(&mut self) {
        if let Some(e) = self.encoder.take() {
            let _ = e.finish();
        }
    }
}

/// `zstd::Decoder` (`zstd::stream::read::Decoder`): decompresses what it
/// reads from `R`, across concatenated frames unless [`Decoder::single_frame`].
pub struct Decoder<'a, R: BufRead> {
    reader: R,
    dctx: rusty_zstd::Decompressor,
    /// Inside a frame that has not ended: EOF here is truncation.
    in_frame: bool,
    single_frame: bool,
    finished: bool,
    _dict: PhantomData<&'a [u8]>,
}

impl<R: Read> Decoder<'static, BufReader<R>> {
    /// A decoder over `reader`.
    pub fn new(reader: R) -> io::Result<Self> {
        Decoder::with_buffer(BufReader::new(reader))
    }

    /// A decoder using `dictionary`.
    pub fn with_dictionary(reader: R, dictionary_bytes: &[u8]) -> io::Result<Self> {
        let mut d = Decoder::with_buffer(BufReader::new(reader))?;
        d.dctx.set_dictionary(dictionary(dictionary_bytes)?);
        Ok(d)
    }
}

impl<R: BufRead> Decoder<'static, R> {
    /// A decoder over an already-buffered reader.
    pub fn with_buffer(reader: R) -> io::Result<Self> {
        Ok(Self {
            reader,
            dctx: rusty_zstd::Decompressor::new(),
            in_frame: false,
            single_frame: false,
            finished: false,
            _dict: PhantomData,
        })
    }
}

impl<'a, R: BufRead> Decoder<'a, R> {
    /// Stop after the first frame instead of reading concatenated frames.
    pub fn single_frame(mut self) -> Self {
        self.single_frame = true;
        self
    }

    /// The inner reader.
    pub fn get_ref(&self) -> &R {
        &self.reader
    }

    /// The inner reader. Reading from it directly corrupts the stream.
    pub fn get_mut(&mut self) -> &mut R {
        &mut self.reader
    }

    /// Return the inner reader.
    pub fn finish(self) -> R {
        self.reader
    }
}

impl<R: BufRead> Read for Decoder<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || self.finished {
            return Ok(0);
        }
        loop {
            let input = self.reader.fill_buf()?;
            let eof = input.is_empty();
            let st = self.dctx.stream(input, out, eof).map_err(io_err)?;
            let consumed = st.input_consumed;
            self.reader.consume(consumed);
            // The end of a frame can be reported by a call that neither
            // consumes nor produces (the last bytes were already drained), so
            // `done` is believed whenever it is said; "inside a frame" is set
            // only by actual progress.
            if st.done {
                self.in_frame = false;
            } else if consumed > 0 || st.output_produced > 0 {
                self.in_frame = true;
            }
            if st.done && self.single_frame {
                self.finished = true;
            }
            if st.output_produced > 0 {
                return Ok(st.output_produced);
            }
            if self.finished {
                return Ok(0);
            }
            if eof {
                if self.in_frame {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "incomplete zstd frame",
                    ));
                }
                return Ok(0);
            }
        }
    }
}

#[cfg(test)]
mod tests;
