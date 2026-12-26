//! Runs only in the filtered process. A synchronous pipe exchange is hidden
//! behind the async JS API. The parent enforces deadlines even in native code.

use std::{
    io::{self, Read, Write},
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use rquickjs::{Context, Function, Promise, Runtime};

use super::frame::MAX_FRAME;

const LIMIT: &[u8] = br#"{"kind":"fault","fault":"limit"}"#;

fn read(max: usize) -> io::Result<String> {
    let mut input = io::stdin().lock();
    let mut header = [0; 4];
    input.read_exact(&mut header)?;
    let len = u32::from_be_bytes(header) as usize;
    if len > max {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; len];
    input.read_exact(&mut data)?;
    String::from_utf8(data).map_err(|_| io::ErrorKind::InvalidData.into())
}

fn write(data: &[u8]) -> io::Result<()> {
    let bytes = if data.len() > MAX_FRAME { LIMIT } else { data };
    let len = u32::try_from(bytes.len()).map_err(|_| io::ErrorKind::InvalidData)?;
    let mut output = io::stdout().lock();
    output.write_all(&len.to_be_bytes())?;
    output.write_all(bytes)?;
    output.flush()
}

fn exchange(message: String) -> rquickjs::Result<String> {
    write(&message.into_bytes())?;
    Ok(read(crate::MAXIMUM_TOOL_RESPONSE_BYTES)?)
}

pub(super) fn run() -> Result<()> {
    super::sandbox::enter()?;
    let source = read(crate::MAXIMUM_LINE_BYTES)?;
    ensure!(!source.is_empty());
    let runtime = Runtime::new()?;
    // Leave space for the mapped program, stack and bridge buffers within
    // the process address-space limit. The parent also enforces wall time.
    runtime.set_memory_limit(24 * 1024 * 1024);
    runtime.set_max_stack_size(512 * 1024);
    let start = Instant::now();
    runtime.set_interrupt_handler(Some(Box::new(move || {
        start.elapsed() > Duration::from_secs(51)
    })));
    let context = Context::full(&runtime)?;
    let outcome = context.with(|ctx| -> rquickjs::Result<String> {
        let execute: Function = ctx.eval(include_str!("worker.js"))?;
        let pipe = Function::new(ctx, exchange)?;
        let promise: Promise = execute.call((source, pipe))?;
        promise.finish()
    });
    match outcome {
        Ok(message) => write(message.as_bytes())?,
        Err(_) => write(br#"{"kind":"fault","fault":"exception"}"#)?,
    }
    Ok(())
}
