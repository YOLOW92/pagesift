//! 1.8 Mesh、1.9 Compute 与 2.0 Runtime Python 绑定，直接委托给 `pagesift::api::Engine`。

use pagesift::Scraper;
use pagesift::api::{ApiError, Engine as ApiEngine};
use pyo3::prelude::*;
use serde_json::Value;

use crate::engine::{Engine, block_on};
use crate::errors::to_py_err;

fn parse_request_raw(request_json: &str) -> Result<Value, ApiError> {
    let parsed: Value = serde_json::from_str(request_json)
        .map_err(|e| ApiError::invalid(format!("invalid request json: {e}")))?;
    if !parsed.is_object() {
        return Err(ApiError::invalid("request json must be a JSON object"));
    }
    Ok(parsed)
}

fn encode_value_raw(val: Value) -> Result<String, ApiError> {
    serde_json::to_string(&val).map_err(|e| ApiError::invalid(format!("serialize response: {e}")))
}

#[pyfunction]
pub fn engine_mesh(py: Python<'_>, engine: &Engine, request_json: String) -> PyResult<String> {
    let scraper = engine.scraper.clone();
    let res = block_on(py, async move {
        let req = parse_request_raw(&request_json)?;
        let val = <Scraper as ApiEngine>::mesh(&scraper, None, req).await?;
        encode_value_raw(val)
    })?;
    res.map_err(|e| to_py_err(&e, None))
}

#[pyfunction]
pub fn aengine_mesh<'py>(
    py: Python<'py>,
    engine: &Engine,
    request_json: String,
) -> PyResult<Bound<'py, PyAny>> {
    let scraper = engine.scraper.clone();
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        let req = parse_request_raw(&request_json).map_err(|e| to_py_err(&e, None))?;
        let val = <Scraper as ApiEngine>::mesh(&scraper, None, req)
            .await
            .map_err(|e| to_py_err(&e, None))?;
        encode_value_raw(val).map_err(|e| to_py_err(&e, None))
    })
}

#[pyfunction]
pub fn engine_compute(py: Python<'_>, engine: &Engine, request_json: String) -> PyResult<String> {
    let scraper = engine.scraper.clone();
    let res = block_on(py, async move {
        let req = parse_request_raw(&request_json)?;
        let val = <Scraper as ApiEngine>::compute(&scraper, None, req).await?;
        encode_value_raw(val)
    })?;
    res.map_err(|e| to_py_err(&e, None))
}

#[pyfunction]
pub fn aengine_compute<'py>(
    py: Python<'py>,
    engine: &Engine,
    request_json: String,
) -> PyResult<Bound<'py, PyAny>> {
    let scraper = engine.scraper.clone();
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        let req = parse_request_raw(&request_json).map_err(|e| to_py_err(&e, None))?;
        let val = <Scraper as ApiEngine>::compute(&scraper, None, req)
            .await
            .map_err(|e| to_py_err(&e, None))?;
        encode_value_raw(val).map_err(|e| to_py_err(&e, None))
    })
}

#[pyfunction]
pub fn engine_runtime(py: Python<'_>, engine: &Engine, request_json: String) -> PyResult<String> {
    let scraper = engine.scraper.clone();
    let res = block_on(py, async move {
        let req = parse_request_raw(&request_json)?;
        let val = <Scraper as ApiEngine>::runtime(&scraper, None, req).await?;
        encode_value_raw(val)
    })?;
    res.map_err(|e| to_py_err(&e, None))
}

#[pyfunction]
pub fn aengine_runtime<'py>(
    py: Python<'py>,
    engine: &Engine,
    request_json: String,
) -> PyResult<Bound<'py, PyAny>> {
    let scraper = engine.scraper.clone();
    pyo3_async_runtimes::tokio::future_into_py(py, async move {
        let req = parse_request_raw(&request_json).map_err(|e| to_py_err(&e, None))?;
        let val = <Scraper as ApiEngine>::runtime(&scraper, None, req)
            .await
            .map_err(|e| to_py_err(&e, None))?;
        encode_value_raw(val).map_err(|e| to_py_err(&e, None))
    })
}
