//! 1.8 Mesh、1.9 Compute 与 2.0 Runtime Node.js Promise 适配器。

use std::future::Future;
use std::sync::Arc;

use napi::bindgen_prelude::*;
use pagesift::api::{ApiError, Engine};
use serde_json::Value;

use crate::error::{self, Fallible};

fn parse_request(request: Option<Value>) -> Fallible<Value> {
    match request {
        None | Some(Value::Null) => Ok(Value::Object(Default::default())),
        Some(Value::Object(map)) => Ok(Value::Object(map)),
        Some(Value::String(raw)) => match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(map)) => Ok(Value::Object(map)),
            Ok(Value::Null) => Ok(Value::Object(Default::default())),
            Ok(_) => Err(ApiError::invalid("request must be a JSON object")),
            Err(e) => Err(ApiError::invalid(format!("invalid request json: {e}"))),
        },
        Some(_) => Err(ApiError::invalid(
            "request must be a JSON object or JSON object string",
        )),
    }
}

fn spawn<'e, F, Fut>(
    env: &'e Env,
    ready: Fallible<Arc<pagesift::Scraper>>,
    request: Option<Value>,
    op: F,
) -> Result<PromiseRaw<'e, Value>>
where
    F: FnOnce(Arc<pagesift::Scraper>, Value) -> Fut + Send + 'static,
    Fut: Future<Output = Fallible<Value>> + Send + 'static,
{
    let prepared = ready.and_then(|core| parse_request(request).map(|req| (core, req)));
    let fut = async move {
        Ok(match prepared {
            Ok((core, req)) => op(core, req).await,
            Err(e) => Err(e),
        })
    };
    env.spawn_future_with_callback(fut, |env, out: Fallible<Value>| {
        out.map_err(|e| error::to_js(env, &e))
    })
}

pub(crate) fn spawn_mesh<'e>(
    env: &'e Env,
    ready: Fallible<Arc<pagesift::Scraper>>,
    request: Option<Value>,
) -> Result<PromiseRaw<'e, Value>> {
    spawn(env, ready, request, |core, req| async move {
        <pagesift::Scraper as Engine>::mesh(&core, None, req).await
    })
}

pub(crate) fn spawn_compute<'e>(
    env: &'e Env,
    ready: Fallible<Arc<pagesift::Scraper>>,
    request: Option<Value>,
) -> Result<PromiseRaw<'e, Value>> {
    spawn(env, ready, request, |core, req| async move {
        <pagesift::Scraper as Engine>::compute(&core, None, req).await
    })
}

pub(crate) fn spawn_runtime<'e>(
    env: &'e Env,
    ready: Fallible<Arc<pagesift::Scraper>>,
    request: Option<Value>,
) -> Result<PromiseRaw<'e, Value>> {
    spawn(env, ready, request, |core, req| async move {
        <pagesift::Scraper as Engine>::runtime(&core, None, req).await
    })
}
