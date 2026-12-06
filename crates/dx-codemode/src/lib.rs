//! Bounded JavaScript worker and its private stdio protocol. This crate has
//! no registry, filesystem tool, provider, or credential dependencies.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::rc::Rc;
use std::time::{Duration, Instant};

use rquickjs::{Array, Context, Ctx, Exception, Function, Object, Promise, Runtime, Value};

pub mod protocol;
use protocol::{
    Budget, EncodedText, FromWorker, Request, SOURCE_LIMIT, ToWorker, VALUE_LIMIT, VERSION,
};

#[cfg(test)]
mod tests;

pub const WORKER_ARG: &str = "--internal-codemode-worker-v1";
const HEAP: usize = 64 * 1024 * 1024;
const STACK: usize = 1024 * 1024;

pub fn worker(mut input: impl Read, mut output: impl Write) -> io::Result<()> {
    let mut budget = Budget::default();
    budget.write(&mut output, &FromWorker::Ready { version: VERSION })?;
    let ToWorker::Start {
        version: VERSION,
        code,
    } = budget.read(&mut input)?
    else {
        return Err(io::Error::other("invalid codemode handshake"));
    };
    if code.len() > SOURCE_LIMIT || code.trim().is_empty() {
        return Err(io::Error::other("invalid codemode source"));
    }

    let mut pipe = Pipe {
        input,
        output,
        budget,
    };
    let result =
        evaluate(&code, Instant::now() + Duration::from_secs(60), &mut pipe).map(EncodedText);
    pipe.budget
        .write(&mut pipe.output, &FromWorker::Finished { result })
}

// The engine pumps jobs synchronously. Submissions are staged while JavaScript
// runs and flushed in order before waiting for a reply or reporting a return.
// This lets Promise.all submit independent calls without making JS own threads.
struct Pending<'js> {
    next_id: u32,
    staged: Vec<(u32, Request)>,
    resolvers: BTreeMap<u32, (Function<'js>, Function<'js>)>,
    budget: Budget,
    exhausted: bool,
}

impl Default for Pending<'_> {
    fn default() -> Self {
        Self {
            next_id: 1,
            staged: Vec::new(),
            resolvers: BTreeMap::new(),
            budget: Budget::default(),
            exhausted: false,
        }
    }
}

impl<'js> Pending<'js> {
    fn submit(
        &mut self,
        ctx: &Ctx<'js>,
        op: &str,
        name: String,
        args: &str,
    ) -> rquickjs::Result<Promise<'js>> {
        let name = if op == "search" {
            name.trim().to_owned()
        } else {
            name
        };
        if name.trim().is_empty() || name.len() > 256 || args.len() > SOURCE_LIMIT {
            return Err(Exception::throw_message(
                ctx,
                "invalid bridge argument size",
            ));
        }
        let request = match op {
            "search" => Request::Search { query: name },
            "schema" => Request::Schema { name },
            "call" => Request::Call {
                name,
                args: serde_json::from_str::<serde_json::Value>(args)
                    .ok()
                    .filter(serde_json::Value::is_object)
                    .ok_or_else(|| Exception::throw_message(ctx, "call requires a JSON object"))?,
            },
            _ => return Err(Exception::throw_message(ctx, "unknown bridge operation")),
        };
        let id = self.next_id;
        let frame = FromWorker::Request { id, request };
        if self.exhausted || self.budget.write(io::sink(), &frame).is_err() {
            self.exhausted = true;
            return Err(Exception::throw_message(
                ctx,
                "codemode IPC traffic limit exceeded",
            ));
        }
        let FromWorker::Request { request, .. } = frame else {
            unreachable!()
        };
        let (promise, resolve, reject) = ctx.promise()?;
        self.next_id += 1;
        self.resolvers.insert(id, (resolve, reject));
        self.staged.push((id, request));
        Ok(promise)
    }
}

trait Bridge {
    fn send(&mut self, requests: Vec<(u32, Request)>) -> io::Result<()>;
    fn receive(&mut self) -> io::Result<ToWorker>;
}

struct Pipe<R, W> {
    input: R,
    output: W,
    budget: Budget,
}

impl<R: Read, W: Write> Bridge for Pipe<R, W> {
    fn send(&mut self, requests: Vec<(u32, Request)>) -> io::Result<()> {
        for (id, request) in requests {
            self.budget
                .write(&mut self.output, &FromWorker::Request { id, request })?;
        }
        Ok(())
    }

    fn receive(&mut self) -> io::Result<ToWorker> {
        self.budget.read(&mut self.input)
    }
}

fn evaluate(code: &str, deadline: Instant, bridge: &mut impl Bridge) -> Result<String, String> {
    let rt = Runtime::new().map_err(|error| error.to_string())?;
    rt.set_memory_limit(HEAP);
    rt.set_max_stack_size(STACK);
    rt.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));
    let context = Context::full(&rt).map_err(|error| error.to_string())?;
    context.with(|ctx| evaluate_in(&ctx, code, deadline, bridge))
}

fn evaluate_in<'js>(
    ctx: &Ctx<'js>,
    code: &str,
    deadline: Instant,
    bridge: &mut impl Bridge,
) -> Result<String, String> {
    let js_error = |error| format!("codemode JavaScript failed: {error}");
    let pending = Rc::new(RefCell::new(Pending::default()));
    let capture = Rc::clone(&pending);
    let setup: Function = ctx.eval(include_str!("bridge.js")).map_err(js_error)?;
    let submit = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>, op: String, name: String, args: String| {
            capture.borrow_mut().submit(&ctx, &op, name, &args)
        },
    )
    .map_err(js_error)?;
    let bindings: Array = setup.call((submit,)).map_err(js_error)?;
    let tools: Object = bindings.get(0).map_err(js_error)?;
    let encode: Function = bindings.get(1).map_err(js_error)?;
    let compile: Function = ctx
        .eval("Object.getPrototypeOf(async function () {}).constructor")
        .map_err(js_error)?;
    let script: Function = compile
        .call(("tools", format!("\"use strict\";\n{code}")))
        .map_err(js_error)?;
    let result: Promise = script.call((tools,)).map_err(js_error)?;

    // Clear Rust-held JS references before returning, including error paths.
    let output = (|| {
        loop {
            ctx.drain_jobs()
                .map_err(|_| "codemode JavaScript job failed".to_owned())?;
            let staged = std::mem::take(&mut pending.borrow_mut().staged);
            bridge.send(staged).map_err(|error| error.to_string())?;
            if pending.borrow().exhausted || Instant::now() >= deadline {
                return Err("codemode worker budget exceeded".to_owned());
            }
            if let Some(result) = result.result::<Value>() {
                if !pending.borrow().resolvers.is_empty() {
                    return Err("script returned with pending bridge requests".to_owned());
                }
                let value = result.map_err(js_error)?;
                let json = !value.is_undefined() && !value.is_string();
                let content: String = encode.call((value,)).map_err(js_error)?;
                if !pending.borrow().resolvers.is_empty() || pending.borrow().exhausted {
                    return Err("result conversion submitted bridge work".to_owned());
                }
                if content.len() > VALUE_LIMIT {
                    return Err("codemode result exceeds 32 KiB".to_owned());
                }
                if json && serde_json::from_str::<serde_json::Value>(&content).is_err() {
                    return Err("codemode result is not UTF-8 JSON".to_owned());
                }
                return Ok(content);
            }
            if pending.borrow().resolvers.is_empty() {
                return Err("script is waiting without a pending bridge request".to_owned());
            }
            let ToWorker::Reply { id, response } =
                bridge.receive().map_err(|error| error.to_string())?
            else {
                return Err("unexpected codemode IPC message".to_owned());
            };
            let (resolve, reject) = pending
                .borrow_mut()
                .resolvers
                .remove(&id)
                .ok_or_else(|| "unexpected codemode reply ID".to_owned())?;
            match response {
                Ok(value) => {
                    let value = ctx
                        .json_parse(value.into_json().to_string())
                        .map_err(js_error)?;
                    resolve.call::<_, ()>((value,)).map_err(js_error)?;
                }
                Err(error) => {
                    let error = Exception::from_message(ctx.clone(), &error).map_err(js_error)?;
                    reject.call::<_, ()>((error,)).map_err(js_error)?;
                }
            }
        }
    })();
    pending.borrow_mut().resolvers.clear();
    output
}

#[cfg(test)]
fn evaluate_for_test(code: &str, budget: Duration) -> Result<String, String> {
    struct NoBridge;
    impl Bridge for NoBridge {
        fn send(&mut self, requests: Vec<(u32, Request)>) -> io::Result<()> {
            assert!(requests.is_empty());
            Ok(())
        }
        fn receive(&mut self) -> io::Result<ToWorker> {
            panic!("the script has no bridge requests")
        }
    }
    evaluate(code, Instant::now() + budget, &mut NoBridge)
}
