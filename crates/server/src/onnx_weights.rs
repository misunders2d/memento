//! The large weights of an ONNX file, so that several sessions can share one copy of them.
//! The file is a protobuf message; only the fields named here are read, everything else is
//! skipped. Called on pinned, hash-checked files.
use ort::value::{DynValue, Tensor};
use std::{
    fs::File,
    io::{BufReader, Read, Seek},
    path::Path,
    sync::Arc,
};

/// Smaller ones stay with each session, which may fold them into others.
const SHARED_BYTES: u64 = 100_000;
const FLOAT: u64 = 1;

type Input = BufReader<File>;
/// Name, shape and values.
type Weight = (String, Vec<usize>, Vec<f32>);

fn invalid() -> std::io::Error {
    std::io::ErrorKind::InvalidData.into()
}
fn varint(input: &mut Input) -> std::io::Result<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let mut byte = [0];
        input.read_exact(&mut byte)?;
        value |= u64::from(byte[0] & 0x7f) << shift;
        if byte[0] < 0x80 {
            return Ok(value);
        }
    }
    Err(invalid())
}
/// Calls `field` with the number and wire type (0 a value, 2 bytes), and the value or byte
/// length, of each field up to `end`.
/// Whatever `field` leaves of a length-delimited one is skipped.
fn fields(
    input: &mut Input,
    end: u64,
    mut field: impl FnMut(&mut Input, (u64, u64), u64) -> std::io::Result<()>,
) -> std::io::Result<()> {
    while input.stream_position()? < end {
        let key = varint(input)?;
        let (value, length) = match key & 7 {
            0 => (varint(input)?, 0),
            1 => (0, 8),
            2 => {
                let length = varint(input)?;
                (length, length)
            }
            5 => (0, 4),
            _ => return Err(invalid()),
        };
        let next = input.stream_position()?.checked_add(length).filter(|next| *next <= end);
        let next = next.ok_or_else(invalid)?;
        field(input, (key >> 3, key & 7), value)?;
        let at = input.stream_position()?;
        input.seek_relative(next.checked_signed_diff(at).ok_or_else(invalid)?)?;
    }
    Ok(())
}
fn tensor(input: &mut Input, end: u64) -> std::io::Result<Option<Weight>> {
    let (mut shape, mut kind, mut name, mut raw) = (Vec::new(), 0, String::new(), None);
    fields(input, end, |input, number, value| {
        match number {
            (1, 0) => shape.push(usize::try_from(value).map_err(|_| invalid())?),
            (2, 0) => kind = value,
            (8, 2) => {
                input.take(value).read_to_string(&mut name)?;
            }
            (9, 2) => raw = Some((input.stream_position()?, value)),
            _ => {}
        }
        Ok(())
    })?;
    let Some((at, bytes)) = raw.filter(|(_, bytes)| kind == FLOAT && *bytes >= SHARED_BYTES) else {
        return Ok(None);
    };
    let back = input.stream_position()?;
    input.seek(std::io::SeekFrom::Start(at))?;
    let mut values = vec![0f32; usize::try_from(bytes / 4).map_err(|_| invalid())?];
    let mut part = vec![0; 1 << 16];
    for values in values.chunks_mut(part.len() / 4) {
        let part = &mut part[..values.len() * 4];
        input.read_exact(part)?;
        for (value, bytes) in values.iter_mut().zip(part.as_chunks::<4>().0) {
            *value = f32::from_le_bytes(*bytes);
        }
    }
    input.seek(std::io::SeekFrom::Start(back))?;
    Ok(Some((name, shape, values)))
}
/// Name and value of every large float weight in `path`.
pub fn read(path: &Path) -> std::io::Result<Vec<(String, Arc<DynValue>)>> {
    let shared = |(name, shape, values): Weight| {
        let value = Tensor::from_array((shape, values)).map_err(|_| invalid())?;
        Ok((name, Arc::new(value.into_dyn())))
    };
    large(path)?.into_iter().map(shared).collect()
}
fn large(path: &Path) -> std::io::Result<Vec<Weight>> {
    const GRAPH: (u64, u64) = (7, 2);
    const INITIALIZER: (u64, u64) = (5, 2);
    let file = File::open(path)?;
    let end = file.metadata()?.len();
    let mut weights = Vec::new();
    fields(&mut BufReader::new(file), end, |input, number, length| {
        if number != GRAPH {
            return Ok(());
        }
        let end = input.stream_position()? + length;
        fields(input, end, |input, number, length| {
            if number == INITIALIZER {
                let end = input.stream_position()? + length;
                weights.extend(tensor(input, end)?);
            }
            Ok(())
        })
    })?;
    Ok(weights)
}

#[cfg(test)]
mod tests {
    use super::*;
    const BIG: usize = SHARED_BYTES as usize / 4;

    fn number(mut value: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        while value > 0x7f {
            bytes.push(value as u8 | 0x80);
            value >>= 7;
        }
        bytes.push(value as u8);
        bytes
    }
    fn value(field: u64, value: u64) -> Vec<u8> {
        [number(field << 3), number(value)].concat()
    }
    fn bytes(field: u64, content: &[u8]) -> Vec<u8> {
        [number(field << 3 | 2), number(content.len() as u64), content.to_vec()].concat()
    }
    fn weight(name: &str, kind: u64, shape: [u64; 2], values: &[f32]) -> Vec<u8> {
        let raw: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        // The name comes after the values, as some writers put it.
        let shape = shape.map(|n| value(1, n)).concat();
        let tensor = [shape, value(2, kind), bytes(9, &raw), bytes(8, name.as_bytes())].concat();
        bytes(5, &tensor)
    }
    fn read_back(content: &[u8]) -> std::io::Result<Vec<Weight>> {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), content).unwrap();
        large(file.path())
    }
    #[test]
    fn finds_the_large_float_weights_and_skips_everything_else() {
        let values: Vec<f32> = (0..BIG).map(|n| n as f32 - 0.5).collect();
        let graph = [
            bytes(1, b"a node"),
            // One value short of the limit, and large but of another type.
            weight("small", FLOAT, [1, BIG as u64 - 1], &values[1..]),
            weight("other", 7, [1, BIG as u64], &values),
            weight("first", FLOAT, [2, BIG as u64 / 2], &values),
            // Fields of a fixed eight and four bytes.
            [number(20 << 3 | 1), vec![0xff; 8], number(21 << 3 | 5), vec![0xff; 4]].concat(),
            weight("second", FLOAT, [BIG as u64, 1], &values),
        ]
        .concat();
        let file = [value(1, 8), bytes(2, b"producer"), bytes(7, &graph), value(5, 300)].concat();
        let found = read_back(&file).unwrap();
        assert_eq!(found.iter().map(|w| w.0.as_str()).collect::<Vec<_>>(), ["first", "second"]);
        assert_eq!((&found[0].1, &found[1].1), (&vec![2, BIG / 2], &vec![BIG, 1]));
        assert!(found.iter().all(|w| w.2 == values));
        assert!(read_back(&[]).unwrap().is_empty());
    }
    #[test]
    fn a_cut_off_or_foreign_file_is_an_error() {
        let whole = bytes(7, &weight("w", FLOAT, [1, BIG as u64], &vec![1.; BIG]));
        assert_eq!(read_back(&whole).unwrap().len(), 1);
        for length in [1, 3, 8, whole.len() / 2, whole.len() - 1] {
            assert!(read_back(&whole[..length]).is_err(), "{length} bytes");
        }
        // A field that is longer than the message it is in.
        assert!(read_back(&bytes(7, &[number(5 << 3 | 2), number(9)].concat())).is_err());
        // A wire type that does not exist, a length without end, and a number without end.
        assert!(read_back(&number(1 << 3 | 3)).is_err());
        assert!(read_back(&[number(7 << 3 | 2), number(u64::MAX)].concat()).is_err());
        assert!(read_back(&[0xff; 11]).is_err());
    }
}
