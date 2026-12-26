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
fn tensor(input: &mut Input, end: u64) -> std::io::Result<Option<(String, Arc<DynValue>)>> {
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
    let value = Tensor::from_array((shape, values)).map_err(|_| invalid())?;
    Ok(Some((name, Arc::new(value.into_dyn()))))
}
/// Name and value of every large float weight in `path`.
pub fn read(path: &Path) -> std::io::Result<Vec<(String, Arc<DynValue>)>> {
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
