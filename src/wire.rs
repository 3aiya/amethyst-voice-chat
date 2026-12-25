//! Minecraft's network encoding (`FriendlyByteBuf`): big-endian numbers, VarInt lengths,
//! UUIDs as two longs and UTF-8 strings with a VarInt byte length.

use std::fmt;

/// A player or group id as the voice protocol sends it: 16 bytes, most significant first.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Uuid(pub u128);

impl Uuid {
    /// Reads the usual `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` text form, dashes optional.
    pub fn parse(text: &str) -> Option<Self> {
        let hex: String = text.chars().filter(|c| *c != '-').collect();
        if hex.len() != 32 {
            return None;
        }
        u128::from_str_radix(&hex, 16).ok().map(Uuid)
    }
}

impl fmt::Display for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let h = format!("{:032x}", self.0);
        write!(f, "{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
    }
}

impl fmt::Debug for Uuid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    /// The data ended before the value did.
    Short,
    /// A length or value is outside what the field allows.
    Invalid,
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WireError::Short => f.write_str("the data ended early"),
            WireError::Invalid => f.write_str("a value is out of range"),
        }
    }
}

pub type WireResult<T> = Result<T, WireError>;

pub struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.data.len() - self.at
    }

    pub fn rest(&mut self) -> &'a [u8] {
        let rest = &self.data[self.at..];
        self.at = self.data.len();
        rest
    }

    pub fn take(&mut self, n: usize) -> WireResult<&'a [u8]> {
        if self.remaining() < n {
            return Err(WireError::Short);
        }
        let out = &self.data[self.at..self.at + n];
        self.at += n;
        Ok(out)
    }

    fn array<const N: usize>(&mut self) -> WireResult<[u8; N]> {
        let mut out = [0; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    pub fn u8(&mut self) -> WireResult<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn bool(&mut self) -> WireResult<bool> {
        Ok(self.u8()? != 0)
    }

    pub fn i16(&mut self) -> WireResult<i16> {
        Ok(i16::from_be_bytes(self.array()?))
    }

    pub fn i32(&mut self) -> WireResult<i32> {
        Ok(i32::from_be_bytes(self.array()?))
    }

    pub fn i64(&mut self) -> WireResult<i64> {
        Ok(i64::from_be_bytes(self.array()?))
    }

    pub fn f32(&mut self) -> WireResult<f32> {
        Ok(f32::from_be_bytes(self.array()?))
    }

    pub fn f64(&mut self) -> WireResult<f64> {
        Ok(f64::from_be_bytes(self.array()?))
    }

    pub fn var_int(&mut self) -> WireResult<i32> {
        let mut value: u32 = 0;
        for i in 0..5 {
            let byte = self.u8()?;
            value |= u32::from(byte & 0x7F) << (7 * i);
            if byte & 0x80 == 0 {
                return Ok(value as i32);
            }
        }
        Err(WireError::Invalid)
    }

    pub fn uuid(&mut self) -> WireResult<Uuid> {
        Ok(Uuid(u128::from_be_bytes(self.array()?)))
    }

    /// A string of at most `max_chars` characters, as `readUtf(max)` reads it.
    pub fn utf(&mut self, max_chars: usize) -> WireResult<String> {
        let len = usize::try_from(self.var_int()?).map_err(|_| WireError::Invalid)?;
        if len > max_chars.saturating_mul(3) {
            return Err(WireError::Invalid);
        }
        let text = std::str::from_utf8(self.take(len)?).map_err(|_| WireError::Invalid)?;
        if text.encode_utf16().count() > max_chars {
            return Err(WireError::Invalid);
        }
        Ok(text.to_owned())
    }

    /// A VarInt length, then that many bytes (`readByteArray(max)`).
    pub fn byte_array(&mut self, max: usize) -> WireResult<&'a [u8]> {
        let len = usize::try_from(self.var_int()?).map_err(|_| WireError::Invalid)?;
        if len > max {
            return Err(WireError::Invalid);
        }
        self.take(len)
    }

    /// Fails unless every byte was read: a payload read with the wrong layout is refused
    /// instead of giving nonsense.
    pub fn finish(&self) -> WireResult<()> {
        if self.remaining() == 0 { Ok(()) } else { Err(WireError::Invalid) }
    }
}

#[derive(Default)]
pub struct Writer {
    out: Vec<u8>,
}

impl Writer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn finish(self) -> Vec<u8> {
        self.out
    }

    pub fn raw(&mut self, bytes: &[u8]) -> &mut Self {
        self.out.extend_from_slice(bytes);
        self
    }

    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.out.push(v);
        self
    }

    pub fn bool(&mut self, v: bool) -> &mut Self {
        self.u8(u8::from(v))
    }

    pub fn i16(&mut self, v: i16) -> &mut Self {
        self.raw(&v.to_be_bytes())
    }

    pub fn i32(&mut self, v: i32) -> &mut Self {
        self.raw(&v.to_be_bytes())
    }

    pub fn i64(&mut self, v: i64) -> &mut Self {
        self.raw(&v.to_be_bytes())
    }

    pub fn f32(&mut self, v: f32) -> &mut Self {
        self.raw(&v.to_be_bytes())
    }

    pub fn f64(&mut self, v: f64) -> &mut Self {
        self.raw(&v.to_be_bytes())
    }

    pub fn var_int(&mut self, v: i32) -> &mut Self {
        let mut v = v as u32;
        loop {
            if v & !0x7F == 0 {
                self.out.push(v as u8);
                return self;
            }
            self.out.push((v as u8 & 0x7F) | 0x80);
            v >>= 7;
        }
    }

    pub fn uuid(&mut self, v: Uuid) -> &mut Self {
        self.raw(&v.0.to_be_bytes())
    }

    pub fn utf(&mut self, v: &str) -> &mut Self {
        self.var_int(v.len() as i32);
        self.raw(v.as_bytes())
    }

    pub fn byte_array(&mut self, v: &[u8]) -> &mut Self {
        self.var_int(v.len() as i32);
        self.raw(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn var_ints_round_trip_with_vanilla_lengths() {
        for (value, len) in [(0, 1), (127, 1), (128, 2), (25565, 3), (i32::MAX, 5), (-1, 5)] {
            let mut w = Writer::new();
            w.var_int(value);
            let bytes = w.finish();
            assert_eq!(bytes.len(), len, "{value}");
            assert_eq!(Reader::new(&bytes).var_int(), Ok(value));
        }
    }

    #[test]
    fn strings_uuids_and_arrays_round_trip() {
        let id = Uuid::parse("069a79f4-44e9-4726-a5be-fca90e38aaf5").unwrap();
        let mut w = Writer::new();
        w.utf("Notch").uuid(id).byte_array(&[1, 2, 3]).f64(1.5);
        let bytes = w.finish();
        let mut r = Reader::new(&bytes);
        assert_eq!(r.utf(16).unwrap(), "Notch");
        assert_eq!(r.uuid().unwrap(), id);
        assert_eq!(r.byte_array(8).unwrap(), &[1, 2, 3]);
        assert_eq!(r.f64().unwrap(), 1.5);
        assert!(r.finish().is_ok());
        assert_eq!(id.to_string(), "069a79f4-44e9-4726-a5be-fca90e38aaf5");
    }

    #[test]
    fn limits_are_enforced() {
        let mut w = Writer::new();
        w.utf("much too long");
        assert_eq!(Reader::new(&w.finish()).utf(4), Err(WireError::Invalid));
        assert_eq!(Reader::new(&[5, 1]).byte_array(8), Err(WireError::Short));
    }
}
