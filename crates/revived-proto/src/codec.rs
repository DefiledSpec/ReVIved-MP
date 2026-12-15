//! Little-endian byte reader/writer used by every message. Hand-written, no serde on the wire.

use std::fmt;

/// Why a packet couldn't be decoded or encoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// Ran out of bytes.
    Short,
    BadMagic,
    /// A peer on another protocol version (`PROTO`).
    BadProto(u16),
    UnknownKind(u8),
    UnknownEvent(u8),
    /// A field had a value the protocol doesn't allow (named).
    BadValue(&'static str),
    /// Bytes left after the body.
    Trailing(usize),
    /// The encoded packet would exceed `MAX_PACKET`.
    TooBig(usize),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Default)]
pub struct Writer {
    pub buf: Vec<u8>,
}

impl Writer {
    pub fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    pub fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn f32(&mut self, v: f32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn f64(&mut self, v: f64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub fn f32s<const N: usize>(&mut self, v: &[f32; N]) {
        v.iter().for_each(|x| self.f32(*x));
    }
    pub fn f64s<const N: usize>(&mut self, v: &[f64; N]) {
        v.iter().for_each(|x| self.f64(*x));
    }
    pub fn bytes(&mut self, v: &[u8]) {
        self.buf.extend_from_slice(v);
    }
    /// u8 length + UTF-8. Longer strings are cut at a char boundary to `max` bytes.
    pub fn str(&mut self, s: &str, max: usize) {
        let mut end = s.len().min(max).min(255);
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        self.u8(end as u8);
        self.bytes(&s.as_bytes()[..end]);
    }
    /// u16 length + raw bytes. Longer slices are truncated to `max` bytes.
    pub fn blob(&mut self, data: &[u8], max: usize) {
        let n = data.len().min(max).min(u16::MAX as usize);
        self.u16(n as u16);
        self.bytes(&data[..n]);
    }
}

pub struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }
    pub fn remaining(&self) -> usize {
        self.buf.len()
    }
    pub fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.buf.len() < n {
            return Err(Error::Short);
        }
        let (a, b) = self.buf.split_at(n);
        self.buf = b;
        Ok(a)
    }
    pub fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into().unwrap())
    }
    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }
    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }
    pub fn f32(&mut self) -> Result<f32> {
        Ok(f32::from_le_bytes(self.array()?))
    }
    pub fn f64(&mut self) -> Result<f64> {
        Ok(f64::from_le_bytes(self.array()?))
    }
    pub fn f32s<const N: usize>(&mut self) -> Result<[f32; N]> {
        let mut out = [0.0; N];
        for x in &mut out {
            *x = self.f32()?;
        }
        Ok(out)
    }
    pub fn f64s<const N: usize>(&mut self) -> Result<[f64; N]> {
        let mut out = [0.0; N];
        for x in &mut out {
            *x = self.f64()?;
        }
        Ok(out)
    }
    pub fn str(&mut self, max: usize) -> Result<String> {
        let n = self.u8()? as usize;
        if n > max {
            return Err(Error::BadValue("string too long"));
        }
        let b = self.take(n)?;
        String::from_utf8(b.to_vec()).map_err(|_| Error::BadValue("utf-8"))
    }
    pub fn blob(&mut self, max: usize) -> Result<Vec<u8>> {
        let n = self.u16()? as usize;
        if n > max {
            return Err(Error::BadValue("blob too long"));
        }
        Ok(self.take(n)?.to_vec())
    }
}
