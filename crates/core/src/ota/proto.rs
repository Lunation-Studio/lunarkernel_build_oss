// SPDX-License-Identifier: Apache-2.0
use anyhow::{Result, bail};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Value<'a> {
    Varint(u64),
    Fixed64(u64),
    Fixed32(u32),
    Bytes(&'a [u8]),
}

pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn varint(&mut self) -> Result<u64> {
        let mut value = 0u64;
        for shift in (0..70).step_by(7) {
            let Some(&byte) = self.data.get(self.pos) else {
                bail!("protobuf: truncated varint");
            };
            self.pos += 1;
            if shift == 63 && byte > 1 {
                bail!("protobuf: varint overflows 64 bits");
            }
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        bail!("protobuf: varint is too long")
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let Some(bytes) = self
            .pos
            .checked_add(len)
            .and_then(|end| self.data.get(self.pos..end))
        else {
            bail!("protobuf: field runs past the end of the message");
        };
        self.pos += len;
        Ok(bytes)
    }

    pub fn next_field(&mut self) -> Result<Option<(u32, Value<'a>)>> {
        if self.pos >= self.data.len() {
            return Ok(None);
        }
        let key = self.varint()?;
        let number = u32::try_from(key >> 3).ok().filter(|n| *n > 0);
        let Some(number) = number else {
            bail!("protobuf: invalid field number");
        };
        let value = match key & 7 {
            0 => Value::Varint(self.varint()?),
            1 => Value::Fixed64(u64::from_le_bytes(
                self.take(8)?.try_into().expect("eight bytes"),
            )),
            2 => {
                let len = usize::try_from(self.varint()?)
                    .map_err(|_| anyhow::anyhow!("protobuf: field is too long"))?;
                Value::Bytes(self.take(len)?)
            }
            5 => Value::Fixed32(u32::from_le_bytes(
                self.take(4)?.try_into().expect("four bytes"),
            )),
            wire => bail!("protobuf: unsupported wire type {wire}"),
        };
        Ok(Some((number, value)))
    }
}

pub fn expect_varint(value: Value<'_>, field: &str) -> Result<u64> {
    match value {
        Value::Varint(v) => Ok(v),
        _ => bail!("protobuf: {field} is not a varint"),
    }
}

pub fn expect_bytes<'a>(value: Value<'a>, field: &str) -> Result<&'a [u8]> {
    match value {
        Value::Bytes(v) => Ok(v),
        _ => bail!("protobuf: {field} is not a length-delimited field"),
    }
}

#[cfg(test)]
pub mod encode {
    pub fn varint(mut value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return out;
            }
            out.push(byte | 0x80);
        }
    }

    pub fn key(number: u32, wire: u8) -> Vec<u8> {
        varint(u64::from(number) << 3 | u64::from(wire))
    }

    pub fn uint(number: u32, value: u64) -> Vec<u8> {
        [key(number, 0), varint(value)].concat()
    }

    pub fn bytes(number: u32, data: &[u8]) -> Vec<u8> {
        [key(number, 2), varint(data.len() as u64), data.to_vec()].concat()
    }
}

#[cfg(test)]
mod tests {
    use super::encode::*;
    use super::*;

    fn fields(data: &[u8]) -> Result<Vec<(u32, Value<'_>)>> {
        let mut reader = Reader::new(data);
        let mut out = Vec::new();
        while let Some(field) = reader.next_field()? {
            out.push(field);
        }
        Ok(out)
    }

    #[test]
    fn decodes_every_wire_type() {
        let mut data = uint(1, 300);
        data.extend(bytes(2, b"abc"));
        data.extend([key(3, 1), 7u64.to_le_bytes().to_vec()].concat());
        data.extend([key(4, 5), 9u32.to_le_bytes().to_vec()].concat());
        data.extend(uint(5, u64::MAX));
        assert_eq!(
            fields(&data).unwrap(),
            vec![
                (1, Value::Varint(300)),
                (2, Value::Bytes(b"abc")),
                (3, Value::Fixed64(7)),
                (4, Value::Fixed32(9)),
                (5, Value::Varint(u64::MAX)),
            ]
        );
    }

    #[test]
    fn rejects_malformed_messages() {
        assert!(fields(&[0x08]).is_err());
        assert!(fields(&[0x08, 0x80]).is_err());
        assert!(fields(&[0x12, 0x05, 1, 2]).is_err());
        assert!(fields(&[0x0b, 0x00]).is_err());
        assert!(fields(&[0x00, 0x01]).is_err());
        let mut long = vec![0x08];
        long.extend([0xff; 10]);
        long.push(0x01);
        assert!(fields(&long).is_err());
        assert!(fields(&[0x12, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f]).is_err());
    }

    #[test]
    fn varint_round_trip() {
        for value in [0u64, 1, 127, 128, 16384, u32::MAX as u64, u64::MAX] {
            let data = uint(1, value);
            assert_eq!(fields(&data).unwrap(), vec![(1, Value::Varint(value))]);
        }
    }
}
