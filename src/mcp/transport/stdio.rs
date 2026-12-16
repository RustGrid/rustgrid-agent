use super::super::{contracts::Client, server::Session};
use std::io::{self, BufRead, Read, Write};

const MAX_FRAME: u64 = 1024 * 1024;
pub(crate) fn run(
    mut input: impl BufRead,
    mut output: impl Write,
    client: &dyn Client,
) -> io::Result<()> {
    let mut session = Session::default();
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = input
            .by_ref()
            .take(MAX_FRAME + 1)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            return Ok(());
        }
        if n as u64 > MAX_FRAME {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MCP frame exceeds 1 MiB",
            ));
        }
        if let Some(reply) = session.handle(&line, client) {
            serde_json::to_writer(&mut output, &reply)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
}
