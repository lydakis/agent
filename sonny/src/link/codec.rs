//! A link's JSON lines. Inspect lengths without walking string contents.
//! Small frames stay inline. Large frames reserve room before encoding,
//! and share a process-wide CPU limit with large decodes.
use super::{LINE_BYTES, SMALL};
use serde_json::Value;
use std::{io, sync::LazyLock};
use tokio::sync::Semaphore;

static WORKERS: LazyLock<Semaphore> = LazyLock::new(|| {
    Semaphore::new(std::thread::available_parallelism().map_or(1, |n| n.get().min(2)))
});

pub(super) async fn work<T: Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let permit = WORKERS.acquire().await.expect("link codec stays open");
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        f()
    })
    .await?
}

pub(super) fn too_long() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "link message exceeds the line limit",
    )
}

struct Buffer {
    bytes: Vec<u8>,
    limit: usize,
}

impl io::Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let end = self.bytes.len() + bytes.len();
        if end > self.limit {
            return Err(too_long());
        }
        if end > self.bytes.capacity() {
            let next = end.max(2 * self.bytes.capacity()).min(self.limit);
            self.bytes.reserve_exact(next - self.bytes.len());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode(value: &Value, initial: usize, limit: usize) -> io::Result<Vec<u8>> {
    use io::Write;
    let mut out = Buffer {
        bytes: Vec::with_capacity(initial.min(limit)),
        limit,
    };
    serde_json::to_writer(&mut out, value).map_err(io::Error::from)?;
    out.write_all(b"\n")?;
    Ok(out.bytes)
}

#[derive(Default)]
struct Bounds {
    min: usize,
    max: usize,
    nodes: usize,
}

impl Bounds {
    fn add(&mut self, min: usize, max: usize) {
        self.min = self.min.saturating_add(min);
        self.max = self.max.saturating_add(max);
    }

    fn string(&mut self, s: &str) {
        let n = s.len();
        self.add(2 + n, 2 + n.saturating_mul(6));
    }

    // After a frame is known to be large, inspect only a bounded number
    // of fields for a tighter reservation. Children of wide objects and
    // arrays need at least one byte each, even before their separators.
    fn visit(&mut self, value: &Value) -> bool {
        self.nodes += 1;
        if self.min > SMALL && self.nodes > 256 {
            self.max = LINE_BYTES;
            return false;
        }
        match value {
            Value::Null | Value::Bool(true) => self.add(4, 4),
            Value::Bool(false) => self.add(5, 5),
            Value::Number(n) => {
                let bytes = n.as_str().len();
                self.add(bytes, bytes);
            }
            Value::String(s) => self.string(s),
            Value::Array(values) => {
                let punctuation = 2 + values.len().saturating_sub(1);
                self.add(punctuation, punctuation);
                return values.iter().all(|v| self.visit(v));
            }
            Value::Object(fields) => {
                let punctuation = 2 + fields.len().saturating_sub(1) + fields.len();
                self.add(punctuation, punctuation);
                return fields.iter().all(|(key, v)| {
                    self.string(key);
                    self.visit(v)
                });
            }
        }
        true
    }
}

pub(super) enum Frame<T> {
    Small(Vec<u8>),
    Large {
        value: T,
        initial: usize,
        reserve: usize,
    },
}

impl<T: std::borrow::Borrow<Value>> Frame<T> {
    pub(super) fn prepare(value: T) -> io::Result<Self> {
        let mut bounds = Bounds::default();
        bounds.add(1, 1); // newline
        bounds.visit(value.borrow());
        if bounds.min > LINE_BYTES {
            return Err(too_long());
        }
        if bounds.min <= SMALL {
            match encode(value.borrow(), bounds.min, SMALL) {
                Ok(line) => return Ok(Self::Small(line)),
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {}
                Err(e) => return Err(e),
            }
        }
        Ok(Self::Large {
            value,
            initial: bounds.min,
            reserve: bounds.max.min(LINE_BYTES),
        })
    }
}

// Keep any admission permit with the work even if the waiter is dropped.
pub(super) async fn large<T: std::borrow::Borrow<Value> + Send + 'static, P: Send + 'static>(
    value: T,
    initial: usize,
    reserve: usize,
    permit: P,
) -> io::Result<(Vec<u8>, P)> {
    work(move || Ok((encode(value.borrow(), initial, reserve)?, permit))).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn priority_and_limits_use_wire_bytes_including_escapes_and_newline() {
        for length in [SMALL - 1, SMALL, SMALL + 1, LINE_BYTES - 1, LINE_BYTES] {
            let value = Value::String("x".repeat(length - 3));
            let line = match Frame::prepare(value).unwrap() {
                Frame::Small(line) => {
                    assert!(length <= SMALL);
                    line
                }
                Frame::Large {
                    value,
                    initial,
                    reserve,
                } => {
                    assert!(length > SMALL);
                    large(value, initial, reserve, ()).await.unwrap().0
                }
            };
            assert_eq!(line.len(), length);
            assert_eq!(line.last(), Some(&b'\n'));
        }
        assert!(Frame::prepare(Value::String("x".repeat(LINE_BYTES - 2))).is_err());
        // Arbitrary-precision numbers keep their entire wire lexeme.
        let digits = "9".repeat(SMALL);
        let number = serde_json::from_str::<Value>(&digits).unwrap();
        assert!(matches!(
            Frame::prepare(number).unwrap(),
            Frame::Large { .. }
        ));
        let escaped = Value::String("\n".repeat(SMALL / 2));
        let expected = serde_json::to_vec(&escaped).unwrap();
        let Frame::Large {
            value,
            initial,
            reserve,
        } = Frame::prepare(escaped).unwrap()
        else {
            panic!("escaped line belongs in the bulk queue");
        };
        let (line, ()) = large(value, initial, reserve, ()).await.unwrap();
        assert_eq!(&line[..line.len() - 1], expected);
        assert!(encode(&Value::String("\n".repeat(100)), 0, 200).is_err());
    }
}
