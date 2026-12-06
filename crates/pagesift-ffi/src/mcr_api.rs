//! 1.8 Mesh、1.9 Compute 与 2.0 Runtime C FFI 分发器：JSON 进，`Value` 出，错误不抛出。

use std::sync::Arc;

use pagesift_core::Scraper;
use pagesift_core::api::Engine;
use serde_json::Value;
use tokio::runtime::Runtime;

use crate::args;
use crate::doc::failure_value;

pub fn mesh(rt: &Runtime, s: &Arc<Scraper>, request_json: Option<&str>) -> Value {
    let req = match args::object(request_json) {
        Ok(m) => Value::Object(m),
        Err(e) => return failure_value(&e),
    };
    match rt.block_on(<Scraper as Engine>::mesh(s.as_ref(), None, req)) {
        Ok(v) => v,
        Err(e) => failure_value(&e),
    }
}

pub fn compute(rt: &Runtime, s: &Arc<Scraper>, request_json: Option<&str>) -> Value {
    let req = match args::object(request_json) {
        Ok(m) => Value::Object(m),
        Err(e) => return failure_value(&e),
    };
    match rt.block_on(<Scraper as Engine>::compute(s.as_ref(), None, req)) {
        Ok(v) => v,
        Err(e) => failure_value(&e),
    }
}

pub fn runtime(rt: &Runtime, s: &Arc<Scraper>, request_json: Option<&str>) -> Value {
    let req = match args::object(request_json) {
        Ok(m) => Value::Object(m),
        Err(e) => return failure_value(&e),
    };
    match rt.block_on(<Scraper as Engine>::runtime(s.as_ref(), None, req)) {
        Ok(v) => v,
        Err(e) => failure_value(&e),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::{CStr, CString};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use serde_json::{Value, json};

    use crate::{
        pagesift_compute, pagesift_engine_free, pagesift_engine_new, pagesift_mesh,
        pagesift_runtime, pagesift_string_free,
    };

    fn parse_c(ptr: *mut std::ffi::c_char) -> Value {
        assert!(!ptr.is_null());
        // SAFETY: `ptr` comes from `pagesift_*` JSON functions and is freed once immediately after.
        let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
        unsafe { pagesift_string_free(ptr) };
        serde_json::from_str(&s).unwrap()
    }

    fn spawn_tiny_http_server() -> (String, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback test server");
        listener
            .set_nonblocking(true)
            .expect("nonblocking test listener");
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let body = "<html><body><h1>Alpha Q3</h1><p>Alpha Corp Q3 revenue reached $135M.</p></body></html>";
            let robots = "User-agent: *\nAllow: /\n";
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut buf = [0u8; 2048];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let is_robots = req.starts_with("GET /robots.txt");
                        let (ctype, payload) = if is_robots {
                            ("text/plain", robots)
                        } else {
                            ("text/html; charset=utf-8", body)
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://127.0.0.1:{port}"), stop, handle)
    }

    #[test]
    fn ffi_mesh_compute_runtime_round_trip_and_null_safety() {
        let (base_url, stop, server_handle) = spawn_tiny_http_server();
        let dir = std::env::temp_dir().join(format!(
            "pagesift-ffi-mcr-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_json = CString::new(
            json!({
                "store_path": dir.to_string_lossy(),
                "allow_private_network": true,
                "request_interval_ms": 0
            })
            .to_string(),
        )
        .unwrap();
        let mut err = std::ptr::null_mut();
        let engine = unsafe { pagesift_engine_new(cfg_json.as_ptr(), &mut err) };
        assert!(!engine.is_null() && err.is_null());

        // --- 1.8 Mesh round trip ---
        let peer_req = CString::new(
            json!({
                "action": "link_peers",
                "nodeId": "peer-ffi-1",
                "endpointUrl": "https://peer1.example/v2/mesh",
                "domains": ["finance"]
            })
            .to_string(),
        )
        .unwrap();
        let peer_res = parse_c(unsafe { pagesift_mesh(engine, peer_req.as_ptr()) });
        assert_eq!(peer_res["success"], true);
        assert_eq!(peer_res["peer"]["nodeId"], "peer-ffi-1");

        let disc_req = CString::new(r#"{"action":"link_discover"}"#).unwrap();
        let disc_res = parse_c(unsafe { pagesift_mesh(engine, disc_req.as_ptr()) });
        assert_eq!(disc_res["success"], true);
        assert!(
            disc_res["nodes"]
                .as_array()
                .is_some_and(|nodes| nodes.iter().any(|n| n["nodeId"] == "peer-ffi-1"))
        );

        let mem_put_req = CString::new(
            json!({
                "action": "memory_put",
                "memoryId": "ffi-mem-1",
                "entityScope": ["AAPL"],
                "payload": { "metric": "revenue", "value": 94.9 }
            })
            .to_string(),
        )
        .unwrap();
        let mem_put_res = parse_c(unsafe { pagesift_mesh(engine, mem_put_req.as_ptr()) });
        assert_eq!(mem_put_res["success"], true);

        let mem_query_req = CString::new(r#"{"action":"memory_query","query":"revenue"}"#).unwrap();
        let mem_query_res = parse_c(unsafe { pagesift_mesh(engine, mem_query_req.as_ptr()) });
        assert_eq!(mem_query_res["success"], true);
        assert!(
            mem_query_res["entries"]
                .as_array()
                .is_some_and(|e| !e.is_empty())
        );

        let mem_stats_req = CString::new(r#"{"action":"memory_stats"}"#).unwrap();
        let mem_stats_res = parse_c(unsafe { pagesift_mesh(engine, mem_stats_req.as_ptr()) });
        assert_eq!(mem_stats_res["success"], true);
        assert!(mem_stats_res["entryCount"].as_u64().unwrap_or(0) >= 1);

        let bad_mesh_req = CString::new(r#"{"action":"no_such_mesh_op"}"#).unwrap();
        let bad_mesh_res = parse_c(unsafe { pagesift_mesh(engine, bad_mesh_req.as_ptr()) });
        assert_eq!(bad_mesh_res["success"], false);
        assert_eq!(bad_mesh_res["error_code"], "INVALID_REQUEST");

        // --- 1.9 Compute round trip ---
        let calc_req = CString::new(
            json!({
                "action": "calc",
                "op": "growth_rate",
                "metric": "capex",
                "basePeriod": "2025Q2",
                "currPeriod": "2025Q3",
                "base": 100.0,
                "curr": 135.0,
                "unit": "ratio"
            })
            .to_string(),
        )
        .unwrap();
        let calc_res = parse_c(unsafe { pagesift_compute(engine, calc_req.as_ptr()) });
        assert_eq!(calc_res["success"], true);
        assert!((calc_res["value"].as_f64().unwrap() - 0.35).abs() < 1e-9);

        let learn_req = CString::new(r#"{"action":"learn_status"}"#).unwrap();
        let learn_res = parse_c(unsafe { pagesift_compute(engine, learn_req.as_ptr()) });
        assert_eq!(learn_res["success"], true);

        let scenario_bad_req = CString::new(
            json!({
                "action": "scenario",
                "scenarioId": "ffi-scen-iso",
                "evidenceKind": "evidence"
            })
            .to_string(),
        )
        .unwrap();
        let scenario_bad_res =
            parse_c(unsafe { pagesift_compute(engine, scenario_bad_req.as_ptr()) });
        assert_eq!(scenario_bad_res["success"], false);
        assert_eq!(scenario_bad_res["error_code"], "ASSERTION_FAILED");

        // --- 2.0 Runtime round trip ---
        let alpha_url = format!("{base_url}/alpha");
        let compile_req = CString::new(
            json!({
                "action": "compile",
                "taskId": "ffi-rt-compile",
                "goal": "Alpha Corp Q3 revenue reached $135M.",
                "targetUrls": [&alpha_url],
                "allowedHosts": ["127.0.0.1"],
                "routeMode": "Native"
            })
            .to_string(),
        )
        .unwrap();
        let compiled = parse_c(unsafe { pagesift_runtime(engine, compile_req.as_ptr()) });
        assert_eq!(compiled["success"], true);
        assert_eq!(compiled["taskId"], "ffi-rt-compile");
        assert!(compiled["plan"].is_object());

        let submit_req = CString::new(
            json!({
                "action": "submit",
                "taskId": "ffi-rt-1",
                "goal": "Alpha Corp Q3 revenue reached $135M.",
                "targetUrls": [&alpha_url],
                "allowedHosts": ["127.0.0.1"],
                "routeMode": "Native"
            })
            .to_string(),
        )
        .unwrap();
        let submitted = parse_c(unsafe { pagesift_runtime(engine, submit_req.as_ptr()) });
        assert_eq!(submitted["success"], true);
        assert_eq!(submitted["status"], "Done");
        assert_eq!(submitted["taskId"], "ffi-rt-1");

        let get_req = CString::new(r#"{"action":"get","taskId":"ffi-rt-1"}"#).unwrap();
        let got = parse_c(unsafe { pagesift_runtime(engine, get_req.as_ptr()) });
        assert_eq!(got["success"], true);
        assert_eq!(got["taskId"], "ffi-rt-1");

        let tasks_req = CString::new(r#"{"action":"tasks"}"#).unwrap();
        let tasks = parse_c(unsafe { pagesift_runtime(engine, tasks_req.as_ptr()) });
        assert_eq!(tasks["success"], true);
        assert!(tasks["tasks"].as_array().is_some_and(|arr| !arr.is_empty()));

        let blocked_req = CString::new(
            json!({
                "action": "submit",
                "taskId": "ffi-rt-blocked",
                "goal": "Disallowed host",
                "targetUrls": [&alpha_url],
                "allowedHosts": ["public.invalid"],
                "routeMode": "Native"
            })
            .to_string(),
        )
        .unwrap();
        let blocked = parse_c(unsafe { pagesift_runtime(engine, blocked_req.as_ptr()) });
        assert_eq!(blocked["success"], true);
        assert_eq!(blocked["status"], "Blocked");

        let missing_req = CString::new(r#"{"action":"get","taskId":"ffi-no-such-task"}"#).unwrap();
        let missing = parse_c(unsafe { pagesift_runtime(engine, missing_req.as_ptr()) });
        assert_eq!(missing["success"], false);
        assert_eq!(missing["error_code"], "NOT_FOUND");

        // --- NULL safety & malformed JSON checks across all 3 C ABI entry points ---
        let null_mesh_engine =
            parse_c(unsafe { pagesift_mesh(std::ptr::null(), disc_req.as_ptr()) });
        assert_eq!(null_mesh_engine["success"], false);
        assert_eq!(null_mesh_engine["error_code"], "INVALID_REQUEST");

        let null_compute_engine =
            parse_c(unsafe { pagesift_compute(std::ptr::null(), calc_req.as_ptr()) });
        assert_eq!(null_compute_engine["success"], false);
        assert_eq!(null_compute_engine["error_code"], "INVALID_REQUEST");

        let null_runtime_engine =
            parse_c(unsafe { pagesift_runtime(std::ptr::null(), tasks_req.as_ptr()) });
        assert_eq!(null_runtime_engine["success"], false);
        assert_eq!(null_runtime_engine["error_code"], "INVALID_REQUEST");

        // NULL request_json must never dereference NULL or panic.
        let null_mesh_req = parse_c(unsafe { pagesift_mesh(engine, std::ptr::null()) });
        assert_eq!(null_mesh_req["success"], true);

        let null_compute_req = parse_c(unsafe { pagesift_compute(engine, std::ptr::null()) });
        assert_eq!(null_compute_req["success"], false);
        assert_eq!(null_compute_req["error_code"], "INVALID_REQUEST");

        let null_runtime_req = parse_c(unsafe { pagesift_runtime(engine, std::ptr::null()) });
        assert_eq!(null_runtime_req["success"], true);

        let bad_json = CString::new("{unclosed").unwrap();
        let non_obj = CString::new("[1,2,3]").unwrap();
        for payload in [&bad_json, &non_obj] {
            for res in [
                parse_c(unsafe { pagesift_mesh(engine, payload.as_ptr()) }),
                parse_c(unsafe { pagesift_compute(engine, payload.as_ptr()) }),
                parse_c(unsafe { pagesift_runtime(engine, payload.as_ptr()) }),
            ] {
                assert_eq!(res["success"], false);
                assert_eq!(res["error_code"], "INVALID_REQUEST");
            }
        }

        // Ephemeral engine without `store_path` must cleanly report UNSUPPORTED_OPTION.
        let mut eph_err = std::ptr::null_mut();
        let ephemeral = unsafe { pagesift_engine_new(std::ptr::null(), &mut eph_err) };
        assert!(!ephemeral.is_null() && eph_err.is_null());
        for res in [
            parse_c(unsafe { pagesift_mesh(ephemeral, disc_req.as_ptr()) }),
            parse_c(unsafe { pagesift_compute(ephemeral, calc_req.as_ptr()) }),
            parse_c(unsafe { pagesift_runtime(ephemeral, tasks_req.as_ptr()) }),
        ] {
            assert_eq!(res["success"], false);
            assert_eq!(res["error_code"], "UNSUPPORTED_OPTION");
        }

        unsafe { pagesift_engine_free(ephemeral) };
        unsafe { pagesift_engine_free(engine) };
        stop.store(true, Ordering::Relaxed);
        let _ = server_handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
