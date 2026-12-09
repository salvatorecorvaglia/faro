use std::io::Read;

use crate::error::{FaroError, Result};
use crate::sql::{self, LexRules};

const CHUNK: usize = 64 * 1024;
const MAX_STATEMENT: usize = crate::budget::MATERIALIZED_BYTES;

/// Visit complete statements from a reader, retaining only an unfinished
/// statement and a read buffer. Larger fragments grow geometrically.
pub(super) fn visit_sql(
    mut source: impl Read,
    rules: LexRules,
    cancel: &tokio_util::sync::CancellationToken,
    mut visit: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    let mut buffer = Vec::new();
    let mut chunk = [0; CHUNK];
    loop {
        if cancel.is_cancelled() {
            return Err(FaroError::Cancelled);
        }
        let target = buffer
            .len()
            .max(CHUNK)
            .min(MAX_STATEMENT + CHUNK - buffer.len());
        let mut read = 0;
        let mut eof = false;
        while read < target {
            if cancel.is_cancelled() {
                return Err(FaroError::Cancelled);
            }
            let size = (target - read).min(CHUNK);
            let amount = source.read(&mut chunk[..size])?;
            if amount == 0 {
                eof = true;
                break;
            }
            buffer.extend_from_slice(&chunk[..amount]);
            read += amount;
        }
        let complete = match std::str::from_utf8(&buffer) {
            Ok(text) => text,
            Err(error) if !eof && error.error_len().is_none() => {
                std::str::from_utf8(&buffer[..error.valid_up_to()]).expect("validated UTF-8 prefix")
            }
            Err(error) => return Err(FaroError::Io(format!("Expected a UTF-8 dump: {error}"))),
        };
        let mut failure = Ok(());
        let mut consume = |statement: &str| {
            if statement.len() > MAX_STATEMENT {
                return Err(FaroError::ResourceLimit(
                    "A SQL statement exceeds the 64 MiB limit.".into(),
                ));
            }
            let statement = statement.trim();
            if cancel.is_cancelled() {
                return Err(FaroError::Cancelled);
            }
            if !sql::is_comment_only(statement) {
                visit(statement)?;
            }
            Ok(())
        };
        let tail = sql::visit_terminated_statements(complete, rules, |statement, _| {
            if failure.is_ok() {
                failure = consume(statement);
            }
        });
        failure?;
        if eof {
            return consume(tail);
        }
        if tail.len() > MAX_STATEMENT {
            return Err(FaroError::ResourceLimit(
                "A SQL statement exceeds the 64 MiB limit.".into(),
            ));
        }
        let consumed = complete.len() - tail.len();
        buffer.drain(..consumed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn keeps_quoted_text_and_utf8_across_read_boundaries() {
        let padding = "a".repeat(CHUNK - "SELECT '".len() - 1);
        let script = format!("SELECT '{padding}é;still quoted'; SELECT $$a;b$$; -- end");
        let mut statements = Vec::new();
        visit_sql(
            script.as_bytes(),
            LexRules::PERMISSIVE,
            &CancellationToken::new(),
            |statement| {
                statements.push(statement.to_owned());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            statements,
            sql::executable_statements(&script, LexRules::PERMISSIVE)
        );
        assert_eq!(statements.len(), 2);
    }

    #[test]
    fn accepts_dumps_larger_than_one_statement_limit() {
        let statement = format!("SELECT '{}';\n", "a".repeat(CHUNK));
        let repeats = MAX_STATEMENT / statement.len() + 1;
        // Generate the input lazily so the fixture itself stays bounded.
        let mut remaining = repeats;
        let mut position = 0;
        struct Repeated<'a> {
            bytes: &'a [u8],
            remaining: &'a mut usize,
            position: &'a mut usize,
        }
        impl Read for Repeated<'_> {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                if *self.remaining == 0 {
                    return Ok(0);
                }
                let length = out.len().min(self.bytes.len() - *self.position);
                out[..length].copy_from_slice(&self.bytes[*self.position..*self.position + length]);
                *self.position += length;
                if *self.position == self.bytes.len() {
                    *self.position = 0;
                    *self.remaining -= 1;
                }
                Ok(length)
            }
        }
        let mut count = 0;
        visit_sql(
            Repeated {
                bytes: statement.as_bytes(),
                remaining: &mut remaining,
                position: &mut position,
            },
            LexRules::PERMISSIVE,
            &CancellationToken::new(),
            |_| {
                count += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(count, repeats);
    }
}
