// iniaku-miner — one miner for epic.iniaku.my.id
//
// Runs XMRig iniaku (RandomX rx/epic on the CPU) and epic-miner iniaku (ProgPoW on the GPU)
// from one config file, shows their output with [CPU]/[GPU] prefixes, restarts them when they
// crash and prints one combined summary every minute (also written to stats.json).
//
// This program is free software: you can redistribute it and/or modify it under the terms of
// the GNU General Public License as published by the Free Software Foundation, either version 3
// of the License, or (at your option) any later version.

use serde::Deserialize;
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const CPU_API_PORT: u16 = 60061;
const GPU2_API_PORT: u16 = 60062;
const SUMMARY_EVERY: Duration = Duration::from_secs(60);
const RESTART_DELAY: Duration = Duration::from_secs(10);
const QUICK_EXIT: Duration = Duration::from_secs(20);
const MAX_QUICK_EXITS: u32 = 3;

#[cfg(windows)]
const EXE: &str = ".exe";
#[cfg(not(windows))]
const EXE: &str = "";

// ---------------------------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct Config {
	wallet: String,
	#[serde(default = "default_worker")]
	worker: String,
	#[serde(default = "default_region")]
	region: String,
	#[serde(default = "default_pass")]
	pass: String,
	#[serde(default)]
	cpu: CpuConfig,
	#[serde(default)]
	gpu: GpuConfig,
	/// Pearl (PRL) address "prl1...": the GPU mines Pearl on pearl.iniaku.my.id between the Epic
	/// ProgPoW/Cuckoo turns (tominer engine, no extra fee). Takes the place of gpu.fallback.
	#[serde(default)]
	pearl_wallet: Option<String>,
	/// Pearl pool, default stratum+ssl://stratum-prl.iniaku.my.id:3361 (plain TCP: port 3360)
	#[serde(default = "default_pearl_url")]
	pearl_url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct CpuConfig {
	#[serde(default = "yes")]
	enabled: bool,
	/// 0 = automatic
	#[serde(default)]
	threads: u32,
	#[serde(default = "yes")]
	huge_pages: bool,
	/// Pool for the ProgPoW/Cuckoo turns (see XMRig iniaku README), e.g.
	/// {"url": "xmr-eu1.nanopool.org:14433", "user": "YOUR_XMR_ADDRESS", "algo": "rx/0", "tls": true}
	#[serde(default)]
	fallback: Option<Value>,
	#[serde(default)]
	extra_args: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct GpuConfig {
	#[serde(default = "yes")]
	enabled: bool,
	/// GPU indexes, e.g. [0, 1, 2], or "all" (default): every GPU on the OpenCL platform the
	/// engines use. Empty after loading = "all", filled in at start by detect_gpus().
	#[serde(default = "default_devices", deserialize_with = "de_devices")]
	devices: Vec<u32>,
	/// "opencl" (AMD, NVIDIA, Intel) or "cuda" (NVIDIA, Linux CUDA package only)
	#[serde(default = "default_driver")]
	driver: String,
	/// Pool for the GPU outside the Epic ProgPoW turn, mined by XMRig (OpenCL), e.g.
	/// {"url": "rvn.pool:443", "user": "YOUR_RVN_ADDRESS.rig1", "algo": "kawpow", "tls": true}
	#[serde(default)]
	fallback: Option<Value>,
	/// OpenCL platform for all GPU engines: "auto" (default: the NVIDIA/AMD platform, so an
	/// integrated Intel GPU listed first is skipped), an index (0 = first) or a vendor name
	/// ("NVIDIA", "AMD", "Intel"). Key: "opencl-platform". Passed to epic-miner as INIAKU_OCL_PLATFORM.
	#[serde(default = "default_platform", alias = "opencl_platform")]
	opencl_platform: Value,
	/// Backend of the GPU fallback: "auto" (CUDA when the xmrig-cuda plugin is next to xmrig,
	/// needed for KawPow on NVIDIA), "cuda" or "opencl" (AMD).
	#[serde(default = "default_backend")]
	fallback_backend: String,
	/// Mine Cuckoo (Cuckatoo19, OpenCL) on the same GPUs during the Epic Cuckoo turns
	/// (~4% of blocks, few miners compete for them). Worker "<worker>-cuckoo".
	#[serde(default = "default_true")]
	cuckoo: bool,
}

impl Default for CpuConfig {
	fn default() -> Self {
		CpuConfig { enabled: true, threads: 0, huge_pages: true, fallback: None, extra_args: vec![] }
	}
}

impl Default for GpuConfig {
	fn default() -> Self {
		GpuConfig { enabled: true, devices: default_devices(), driver: default_driver(), fallback: None, opencl_platform: default_platform(), fallback_backend: default_backend(), cuckoo: true }
	}
}

fn yes() -> bool {
	true
}
fn default_pearl_url() -> String {
	"stratum+ssl://stratum-prl.iniaku.my.id:3361".into()
}
fn default_worker() -> String {
	"rig1".into()
}
fn default_region() -> String {
	"auto".into()
}
fn default_pass() -> String {
	"x".into()
}
fn default_true() -> bool {
	true
}

fn default_devices() -> Vec<u32> {
	vec![]
}

/// "devices": "all" (also "auto", "", "*") is stored as an empty list. Users write GPU lists in
/// many ways, so all of these mean GPUs 0-3: [0, 1, 2, 3], "0,1,2,3", "0 1 2 3", "0;1;2;3",
/// ["0", "1", "2", "3"], "0-3". A single number (2 or "2") means only that GPU.
fn de_devices<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<u32>, D::Error> {
	parse_devices(&Value::deserialize(d)?).map_err(serde::de::Error::custom)
}

fn parse_devices(v: &Value) -> Result<Vec<u32>, String> {
	const HINT: &str = "gpu.devices must be \"all\" or GPU numbers, e.g. [0, 1, 2, 3] or \"0,1,2,3\"";
	let mut out: Vec<u32> = Vec::new();
	let mut push = |n: u32, out: &mut Vec<u32>| {
		if !out.contains(&n) {
			out.push(n);
		}
	};
	let parse_text = |t: &str, out: &mut Vec<u32>, push: &mut dyn FnMut(u32, &mut Vec<u32>)| -> Result<bool, String> {
		let t = t.trim().trim_matches(|c| c == '[' || c == ']').trim();
		if t.is_empty() || t == "*" || t.eq_ignore_ascii_case("all") || t.eq_ignore_ascii_case("auto") {
			return Ok(true);
		}
		for part in t.split(|c: char| c == ',' || c == ';' || c.is_whitespace()).filter(|p| !p.is_empty()) {
			if let Some((a, b)) = part.split_once('-') {
				let (a, b) = (a.trim().parse::<u32>().map_err(|_| HINT)?, b.trim().parse::<u32>().map_err(|_| HINT)?);
				if a > b || b - a > 63 {
					return Err(HINT.into());
				}
				for n in a..=b {
					push(n, out);
				}
			} else {
				push(part.parse::<u32>().map_err(|_| HINT)?, out);
			}
		}
		Ok(false)
	};
	match v {
		Value::Null => return Ok(vec![]),
		Value::String(s) => {
			if parse_text(s, &mut out, &mut push)? {
				return Ok(vec![]);
			}
		}
		Value::Number(n) => push(n.as_u64().filter(|n| *n < 64).ok_or(HINT)? as u32, &mut out),
		Value::Array(a) => {
			for item in a {
				match item {
					Value::Number(n) => push(n.as_u64().filter(|n| *n < 64).ok_or(HINT)? as u32, &mut out),
					Value::String(s) => {
						if parse_text(s, &mut out, &mut push)? {
							return Ok(vec![]);
						}
					}
					_ => return Err(HINT.into()),
				}
			}
		}
		_ => return Err(HINT.into()),
	}
	if out.iter().any(|n| *n >= 64) {
		return Err(HINT.into());
	}
	Ok(out)
}

/// Counts the GPUs on the OpenCL platform epic-miner picks (same rule as its pickPlatform():
/// the configured opencl-platform, else the first platform with an NVIDIA/AMD GPU, else the
/// first with any GPU). Returns (GPU count, platform label).
fn detect_gpus(platform: &Value) -> Result<(usize, String), String> {
	use std::ffi::c_void;
	type GetPlatformIds = unsafe extern "system" fn(u32, *mut *mut c_void, *mut u32) -> i32;
	type GetPlatformInfo = unsafe extern "system" fn(*mut c_void, u32, usize, *mut c_void, *mut usize) -> i32;
	type GetDeviceIds = unsafe extern "system" fn(*mut c_void, u64, u32, *mut *mut c_void, *mut u32) -> i32;
	const CL_PLATFORM_NAME: u32 = 0x0902;
	const CL_PLATFORM_VENDOR: u32 = 0x0903;
	const CL_DEVICE_TYPE_GPU_ACCEL: u64 = (1 << 2) | (1 << 3);

	let names: &[&str] = if cfg!(windows) { &["OpenCL.dll"] } else { &["libOpenCL.so.1", "libOpenCL.so"] };
	let lib = names
		.iter()
		.find_map(|n| unsafe { libloading::Library::new(n).ok() })
		.ok_or("no OpenCL driver found (OpenCL.dll / libOpenCL.so)")?;
	unsafe {
		let get_ids: libloading::Symbol<GetPlatformIds> = lib.get(b"clGetPlatformIDs\0").map_err(|e| e.to_string())?;
		let get_info: libloading::Symbol<GetPlatformInfo> = lib.get(b"clGetPlatformInfo\0").map_err(|e| e.to_string())?;
		let get_devs: libloading::Symbol<GetDeviceIds> = lib.get(b"clGetDeviceIDs\0").map_err(|e| e.to_string())?;

		let mut n = 0u32;
		if get_ids(0, std::ptr::null_mut(), &mut n) != 0 || n == 0 {
			return Err("no OpenCL platform".into());
		}
		let mut ids = vec![std::ptr::null_mut::<c_void>(); n as usize];
		if get_ids(n, ids.as_mut_ptr(), std::ptr::null_mut()) != 0 {
			return Err("clGetPlatformIDs failed".into());
		}
		let info = |p: *mut c_void, what: u32| -> String {
			let mut buf = vec![0u8; 256];
			let mut len = 0usize;
			if get_info(p, what, buf.len(), buf.as_mut_ptr() as *mut c_void, &mut len) != 0 {
				return String::new();
			}
			buf.truncate(len.min(buf.len()));
			String::from_utf8_lossy(&buf).trim_end_matches('\0').trim().to_string()
		};
		let label = |p| format!("{} / {}", info(p, CL_PLATFORM_NAME), info(p, CL_PLATFORM_VENDOR));
		let gpus = |p: *mut c_void| -> usize {
			let mut c = 0u32;
			if get_devs(p, CL_DEVICE_TYPE_GPU_ACCEL, 0, std::ptr::null_mut(), &mut c) != 0 {
				return 0;
			}
			c as usize
		};

		let pick = match platform_env(platform) {
			Some(sel) if sel.chars().all(|c| c.is_ascii_digit()) => sel.parse::<usize>().ok().filter(|i| *i < ids.len()),
			Some(sel) => ids.iter().position(|p| label(*p).to_lowercase().contains(&sel.to_lowercase())),
			None => None,
		}
		.or_else(|| {
			ids.iter().position(|p| {
				let l = label(*p).to_lowercase();
				(l.contains("nvidia") || l.contains("amd") || l.contains("advanced micro")) && gpus(*p) > 0
			})
		})
		.or_else(|| ids.iter().position(|p| gpus(*p) > 0))
		.unwrap_or(0);

		Ok((gpus(ids[pick]), label(ids[pick])))
	}
}
fn default_backend() -> String {
	"auto".into()
}
fn default_platform() -> Value {
	json!("auto")
}

fn platform_is_auto(v: &Value) -> bool {
	v.is_null() || v.as_str().map(|s| s.trim().is_empty() || s.eq_ignore_ascii_case("auto")).unwrap_or(false)
}

/// INIAKU_OCL_PLATFORM for epic-miner (ProgPoW + Cuckoo), None = let the engines choose.
fn platform_env(v: &Value) -> Option<String> {
	if platform_is_auto(v) {
		return None;
	}
	match v {
		Value::Number(n) => Some(n.to_string()),
		Value::String(s) => Some(s.trim().to_string()),
		_ => None,
	}
}

/// XMRig's "platform" for the GPU fallback: its own AUTO only finds AMD, so pick by driver.
fn xmrig_platform(v: &Value) -> Value {
	if platform_is_auto(v) {
		json!(if nvidia_present() { "NVIDIA" } else { "AMD" })
	} else {
		v.clone()
	}
}
fn default_driver() -> String {
	"auto".into()
}

/// ProgPoW backend: "auto" (default) = OpenCL, proven on NVIDIA and AMD and as fast as CUDA
/// (ProgPoW is memory-bound; RTX 4060 / 4070 SUPER measured equal, 2026-11-27). When the OpenCL
/// engine cannot start on an NVIDIA rig, the CUDA engine (gpu-cuda/epic-miner) takes over (see main).
fn resolve_gpu_driver(config: &Config, _base: &Path) -> String {
	match config.gpu.driver.as_str() {
		"cuda" | "opencl" => config.gpu.driver.clone(),
		_ => "opencl".into(),
	}
}

fn cuda_engine(base: &Path) -> PathBuf {
	base.join("gpu-cuda").join(format!("epic-miner{}", EXE))
}

fn load_config(path: &Path) -> Result<Config, String> {
	let text = fs::read_to_string(path).map_err(|e| format!("cannot read {}: {}", path.display(), e))?;
	let mut config: Config = serde_json::from_str(&text).map_err(|e| format!("{}: {}", path.display(), e))?;
	// "<address>" copied with the placeholder brackets: strip them (pools reject '<' '>')
	for fb in [config.cpu.fallback.as_mut(), config.gpu.fallback.as_mut()].into_iter().flatten() {
		if let Some(u) = fb.get("user").and_then(Value::as_str) {
			let clean: String = u.chars().filter(|c| !matches!(c, '<' | '>') && !c.is_whitespace()).collect();
			if clean != u {
				fb["user"] = json!(clean);
			}
		}
	}

	if config.wallet.trim().is_empty() || config.wallet.starts_with("YOUR_") {
		return Err(format!("set your Epic address in {}: \"wallet\": \"es...\"", path.display()));
	}
	// Pearl: empty or the YOUR_ placeholder = off; "<prl1...>" copied with brackets is cleaned
	if let Some(pw) = config.pearl_wallet.take() {
		let clean: String = pw.chars().filter(|c| !matches!(c, '<' | '>') && !c.is_whitespace()).collect();
		if !clean.is_empty() && !clean.starts_with("YOUR_") {
			if !clean.starts_with("prl1") {
				return Err(format!("\"pearl-wallet\" in {} must be a Pearl address (prl1...), got \"{}\"", path.display(), clean));
			}
			config.pearl_wallet = Some(clean);
		}
	}
	if config.wallet.contains(' ') || config.worker.contains(' ') || config.worker.contains('.') {
		return Err("wallet and worker must not contain spaces, worker must not contain '.'".into());
	}
	if !["auto", "id", "us", "au", "eu"].contains(&config.region.as_str()) {
		return Err(format!("unknown region \"{}\" (valid: auto, id, us, eu, au)", config.region));
	}
	if !["auto", "opencl", "cuda"].contains(&config.gpu.driver.as_str()) {
		return Err(format!("unknown gpu driver \"{}\" (valid: auto, opencl, cuda)", config.gpu.driver));
	}
	if !config.cpu.enabled && !config.gpu.enabled {
		return Err("both cpu and gpu are disabled".into());
	}

	Ok(config)
}

// ---------------------------------------------------------------------------------------------
// Configs of the two engines
// ---------------------------------------------------------------------------------------------

fn write_cpu_config(config: &Config, dir: &Path) -> Result<PathBuf, String> {
	let mut pools = vec![json!({
		"user": format!("{}.{}-cpu", config.wallet, config.worker),
		"pass": config.pass,
	})];
	if let Some(fallback) = &config.cpu.fallback {
		if !fallback.is_object() || fallback.get("url").is_none() || fallback.get("user").is_none() {
			return Err("cpu.fallback needs at least \"url\" and \"user\"".into());
		}
		pools.push(fallback.clone());
	}

	let xmrig = json!({
		"autosave": false,
		"donate-level": 0,
		"region": config.region,
		"colors": false,
		"print-time": 60,
		"cpu": { "enabled": true, "huge-pages": config.cpu.huge_pages, "max-threads-hint": 100 },
		"randomx": { "init": -1, "mode": "auto", "1gb-pages": false },
		"http": { "enabled": true, "host": "127.0.0.1", "port": CPU_API_PORT, "access-token": null, "restricted": true },
		"pools": pools,
	});

	let path = dir.join("config.json");
	fs::write(&path, serde_json::to_string_pretty(&xmrig).unwrap()).map_err(|e| format!("{}: {}", path.display(), e))?;
	Ok(path)
}

/// XMRig on the GPU (OpenCL) for the fallback pool; paused by iniaku-miner during the ProgPoW turn.
#[cfg(windows)]
const CUDA_PLUGIN: &str = "xmrig-cuda.dll";
#[cfg(not(windows))]
const CUDA_PLUGIN: &str = "libxmrig-cuda.so";

/// NVIDIA driver installed? ("auto" fallback backend: CUDA only on NVIDIA, AMD/Intel use OpenCL/wgpu)
fn nvidia_present() -> bool {
	#[cfg(windows)]
	{
		let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
		Path::new(&root).join("System32").join("nvcuda.dll").exists()
	}
	#[cfg(not(windows))]
	{
		Path::new("/proc/driver/nvidia/version").exists()
	}
}

/// XMRig on the GPU for the fallback pool; paused by iniaku-miner during the ProgPoW turn.
/// Returns the config path and the extra command line arguments (device selection).
fn write_gpu2_config(config: &Config, dir: &Path, xmrig_dir: &Path, token: &str) -> Result<(PathBuf, Vec<String>), String> {
	let mut fallback = config.gpu.fallback.clone().unwrap_or(Value::Null);
	if !fallback.is_object() || fallback.get("url").is_none() || fallback.get("user").is_none() {
		return Err("gpu.fallback needs at least \"url\" and \"user\"".into());
	}
	if fallback.get("algo").is_none() && fallback.get("coin").is_none() {
		fallback["algo"] = json!("kawpow");
	}

	let plugin = xmrig_dir.join(CUDA_PLUGIN);
	let cuda = match config.gpu.fallback_backend.as_str() {
		"cuda" => true,
		"opencl" => false,
		_ => plugin.exists() && nvidia_present(),
	};
	if cuda && !plugin.exists() {
		return Err(format!("gpu.fallback-backend \"cuda\" needs {}", plugin.display()));
	}

	let devices = config.gpu.devices.iter().map(|d| d.to_string()).collect::<Vec<_>>().join(",");
	let xmrig = json!({
		"autosave": false,
		"donate-level": 0,
		"colors": false,
		"print-time": 60,
		"cpu": { "enabled": false },
		"opencl": { "enabled": !cuda, "cache": true, "loader": null, "platform": xmrig_platform(&config.gpu.opencl_platform), "adl": true },
		"cuda": { "enabled": cuda, "loader": if cuda { json!(plugin.display().to_string()) } else { Value::Null }, "nvml": true },
		"http": { "enabled": true, "host": "127.0.0.1", "port": GPU2_API_PORT, "access-token": token, "restricted": false },
		"pools": [fallback],
	});

	fs::create_dir_all(dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
	let path = dir.join("config.json");
	fs::write(&path, serde_json::to_string_pretty(&xmrig).unwrap()).map_err(|e| format!("{}: {}", path.display(), e))?;
	let args = vec![if cuda { format!("--cuda-devices={}", devices) } else { format!("--opencl-devices={}", devices) }];
	Ok((path, args))
}

fn write_gpu_config(config: &Config, dir: &Path, gpu_driver: &str) -> Result<PathBuf, String> {
	let driver = if gpu_driver == "cuda" { 1 } else { 2 };
	let mut gpus = String::new();
	for device in &config.gpu.devices {
		gpus += &format!("\n[[mining.gpu_config]]\ndevice = {}\ndriver = {}\n", device, driver);
	}

	let toml = format!(
		r#"# Generated by iniaku-miner from iniaku-miner.json; edits here are overwritten.
[logging]
log_to_stdout = true
stdout_log_level = "Info"
log_to_file = true
file_log_level = "Info"
log_file_path = "epic-miner.log"
log_file_append = false

[mining]
algorithm = "ProgPow"
run_tui = false
stratum_server_addr = "{region}.epic.iniaku.my.id:3334"
stratum_server_tls_enabled = true
stratum_server_login = "{wallet}.{worker}-gpu"
stratum_server_password = "{pass}"
miner_plugin_dir = "plugins"

[mining.randomx_config]
threads = 1
jit = true
large_pages = false
hard_aes = true
{gpus}
# Required by the config format, not used for ProgPoW.
[[mining.miner_plugin_config]]
plugin_name = "cuckatoo_lean_cpu_compat_19"
[mining.miner_plugin_config.parameters]
nthreads = 1
"#,
		region = if config.region == "auto" { "id" } else { &config.region },
		wallet = config.wallet,
		worker = config.worker,
		pass = config.pass.replace('"', ""),
		gpus = gpus,
	);

	let path = dir.join("epic-miner.toml");
	fs::write(&path, toml).map_err(|e| format!("{}: {}", path.display(), e))?;
	Ok(path)
}

/// epic-miner for the Cuckoo turns: Cuckatoo19 OpenCL plugin, one block per GPU.
/// Runs in its own directory (log, config); plugins come from gpu/plugins.
fn write_cuckoo_config(config: &Config, dir: &Path, plugin_dir: &Path) -> Result<PathBuf, String> {
	fs::create_dir_all(dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
	// 0 = let the plugin choose (or follow INIAKU_OCL_PLATFORM); its own 1/2 codes mean AMD/NVIDIA.
	let platform = 0;
	let mut plugins = String::new();
	for device in &config.gpu.devices {
		plugins += &format!(
			"\n[[mining.miner_plugin_config]]\nplugin_name = \"ocl_cuckatoo\"\n[mining.miner_plugin_config.parameters]\nplatform = {}\ndevice = {}\nedge_bits = 19\n",
			platform, device
		);
	}
	let toml = format!(
		r#"# Generated by iniaku-miner from iniaku-miner.json; edits here are overwritten.
[logging]
log_to_stdout = true
stdout_log_level = "Info"
log_to_file = true
file_log_level = "Info"
log_file_path = "epic-miner.log"
log_file_append = false

[mining]
algorithm = "Cuckoo"
run_tui = false
stratum_server_addr = "{region}.epic.iniaku.my.id:3334"
stratum_server_tls_enabled = true
stratum_server_login = "{wallet}.{worker}-cuckoo"
stratum_server_password = "{pass}"
miner_plugin_dir = "{plugin_dir}"

[mining.randomx_config]
threads = 1
jit = true
large_pages = false
hard_aes = true
{plugins}"#,
		region = if config.region == "auto" { "id" } else { &config.region },
		wallet = config.wallet,
		worker = config.worker,
		pass = config.pass.replace('"', ""),
		plugin_dir = plugin_dir.display().to_string().replace('\\', "/"),
		plugins = plugins,
	);
	let path = dir.join("epic-miner.toml");
	fs::write(&path, toml).map_err(|e| format!("{}: {}", path.display(), e))?;
	Ok(path)
}

// ---------------------------------------------------------------------------------------------
// Stats
// ---------------------------------------------------------------------------------------------

#[derive(Default, Clone)]
struct GpuStats {
	hashrate: f64,
	accepted: u64,
	rejected: u64,
	waiting: bool,
	/// Algorithm of the latest Epic job ("progpow", "randomx", "cuckoo"), empty until the first job.
	turn: String,
}

#[derive(Default, Clone)]
struct CpuStats {
	hashrate: f64,
	accepted: u64,
	rejected: u64,
	pool: String,
}

fn parse_gpu_line(line: &str, stats: &Mutex<GpuStats>) {
	let mut s = stats.lock().unwrap();
	if let Some(i) = line.find("Mining: Cuck(at)oo at ") {
		let rest = &line[i + "Mining: Cuck(at)oo at ".len()..];
		if let Some(n) = rest.split_whitespace().next().and_then(|n| n.parse::<f64>().ok()) {
			s.hashrate = n;
			s.waiting = false;
		}
	} else if let Some(i) = line.find("Mining: ProgPow at ") {
		let rest = &line[i + "Mining: ProgPow at ".len()..];
		if let Some(n) = rest.split_whitespace().next().and_then(|n| n.parse::<f64>().ok()) {
			s.hashrate = n;
			s.waiting = false;
		}
	} else if line.contains("Waiting for ") && line.contains(" turn (network is mining") {
		// epic-miner outside its turn (ProgPoW since epic-miner 2.3.1-iniaku.17, Cuckoo before):
		// solvers are paused, so no speed instead of the last measured one.
		s.hashrate = 0.0;
		s.waiting = true;
	} else if line.contains("Got a new job") {
		if let Some(i) = line.rfind("algorithm: \"") {
			let rest = &line[i + "algorithm: \"".len()..];
			if let Some(end) = rest.find('"') {
				s.turn = rest[..end].to_string();
			}
		}
	} else if line.contains("Share Accepted") {
		s.accepted += 1;
	} else if line.contains("Failed to submit a solution") {
		s.rejected += 1;
	}
}

fn http(port: u16, method: &str, path: &str, token: Option<&str>, body: Option<&str>) -> Option<Value> {
	let mut stream = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(2)).ok()?;
	stream.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
	let body = body.unwrap_or("");
	let auth = token.map(|t| format!("Authorization: Bearer {}\r\n", t)).unwrap_or_default();
	let request = format!(
		"{} {} HTTP/1.0\r\nHost: 127.0.0.1\r\n{}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
		method, path, auth, body.len(), body
	);
	stream.write_all(request.as_bytes()).ok()?;
	let mut response = String::new();
	stream.read_to_string(&mut response).ok()?;
	let start = response.find("\r\n\r\n")? + 4;
	// XMRig's HTTP server may write the response twice on one connection: take the first value.
	serde_json::Deserializer::from_str(&response[start..]).into_iter::<Value>().next()?.ok()
}

/// pause/resume an XMRig through its JSON-RPC API
fn xmrig_rpc(port: u16, token: &str, method: &str) -> bool {
	let body = format!("{{\"method\":\"{}\",\"id\":1,\"jsonrpc\":\"2.0\"}}", method);
	// XMRig answers {"result": {"status": "OK"}, "error": null, ...}
	http(port, "POST", "/json_rpc", Some(token), Some(&body)).map(|v| v["error"].is_null() && !v["result"].is_null()).unwrap_or(false)
}

fn query_xmrig(port: u16, token: Option<&str>, stats: &Mutex<CpuStats>) {
	let body = http(port, "GET", "/2/summary", token, None);

	let mut s = stats.lock().unwrap();
	match body {
		Some(v) => {
			let total = &v["hashrate"]["total"];
			s.hashrate = total[0].as_f64().or_else(|| total[1].as_f64()).unwrap_or(0.0);
			s.accepted = v["results"]["shares_good"].as_u64().unwrap_or(0);
			s.rejected = v["results"]["shares_total"].as_u64().unwrap_or(0).saturating_sub(s.accepted);
			s.pool = v["connection"]["pool"].as_str().unwrap_or("").to_string();
		}
		None => s.hashrate = 0.0,
	}
}

/// pause/resume tominer (Pearl) through its control API (needs --api-key + --api-control pause)
fn tominer_pause(port: u16, token: &str, pause: bool) -> bool {
	let path = if pause { "/control/pause" } else { "/control/resume" };
	// tominer answers a JSON list of GPU pause states, or {"error": ...}
	http(port, "POST", path, Some(token), Some("")).map(|v| v.get("error").is_none()).unwrap_or(false)
}

fn query_tominer(port: u16, token: &str, stats: &Mutex<CpuStats>) {
	let body = http(port, "GET", "/summary", Some(token), None);
	let mut s = stats.lock().unwrap();
	match body {
		Some(v) => {
			s.hashrate = v["hashrate"].as_f64().unwrap_or(0.0);
			s.accepted = v["accepted_shares"].as_u64().unwrap_or(0);
			s.rejected = v["invalid_shares"].as_u64().unwrap_or(0) + v["stale_shares"].as_u64().unwrap_or(0);
			s.pool = v["pool"]["url"].as_str().unwrap_or("").to_string();
		}
		None => s.hashrate = 0.0,
	}
}

fn format_rate(hs: f64) -> String {
	match hs {
		x if x >= 1e15 => format!("{:.2} PH/s", x / 1e15),
		x if x >= 1e12 => format!("{:.2} TH/s", x / 1e12),
		x if x >= 1e9 => format!("{:.2} GH/s", x / 1e9),
		x if x >= 1e6 => format!("{:.2} MH/s", x / 1e6),
		x if x >= 1e3 => format!("{:.2} kH/s", x / 1e3),
		x => format!("{:.0} H/s", x),
	}
}

// ---------------------------------------------------------------------------------------------
// Engines (child processes)
// ---------------------------------------------------------------------------------------------

struct Engine {
	tag: &'static str,
	dir: PathBuf,
	program: PathBuf,
	args: Vec<String>,
	child: Option<Child>,
	started: Instant,
	quick_exits: u32,
	restart_at: Option<Instant>,
	gave_up: bool,
}

impl Engine {
	fn new(tag: &'static str, dir: PathBuf, program: PathBuf, args: Vec<String>) -> Engine {
		Engine { tag, dir, program, args, child: None, started: Instant::now(), quick_exits: 0, restart_at: None, gave_up: false }
	}

	fn start(&mut self, gpu: Option<Arc<Mutex<GpuStats>>>) {
		log(&format!("[{}] starting {}", self.tag, self.program.display()));

		let spawned = Command::new(&self.program)
			.args(&self.args)
			.current_dir(&self.dir)
			.stdin(Stdio::null())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.spawn();

		match spawned {
			Ok(mut child) => {
				let tag = self.tag;
				for reader in [
					child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>),
					child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>),
				]
				.into_iter()
				.flatten()
				{
					let gpu = gpu.clone();
					thread::spawn(move || {
						for line in BufReader::new(reader).lines() {
							let Ok(line) = line else { break };
							let line = strip_ansi(&line);
							if line.trim().is_empty() {
								continue;
							}
							if let Some(stats) = &gpu {
								parse_gpu_line(&line, stats);
							}
							println!("[{}] {}", tag, line);
						}
					});
				}
				self.child = Some(child);
				self.started = Instant::now();
			}
			Err(e) => {
				log(&format!("[{}] cannot start {}: {}", self.tag, self.program.display(), e));
				// counts as a quick exit (started was still the previous run's time, so a missing or
				// blocked engine was retried forever and never gave up / fell back)
				self.started = Instant::now();
				self.exited();
			}
		}
	}

	fn exited(&mut self) {
		self.child = None;
		if self.started.elapsed() < QUICK_EXIT {
			self.quick_exits += 1;
		} else {
			self.quick_exits = 0;
		}

		if self.quick_exits >= MAX_QUICK_EXITS {
			self.gave_up = true;
			log(&format!(
				"[{}] stopped after {} quick exits in a row — check the messages above{}",
				self.tag,
				self.quick_exits,
				if self.tag == "GPU" { " (no GPU / driver? set \"gpu\": {\"enabled\": false} to mine CPU only)" } else { "" }
			));
		} else {
			self.restart_at = Some(Instant::now() + RESTART_DELAY);
			log(&format!("[{}] exited, restarting in {} s", self.tag, RESTART_DELAY.as_secs()));
		}
	}

	fn poll(&mut self, gpu: Option<Arc<Mutex<GpuStats>>>) {
		if self.gave_up {
			return;
		}
		if let Some(child) = &mut self.child {
			if let Ok(Some(status)) = child.try_wait() {
				log(&format!("[{}] exited with {}", self.tag, status));
				self.exited();
			}
		} else if let Some(at) = self.restart_at {
			if Instant::now() >= at {
				self.restart_at = None;
				self.start(gpu);
			}
		}
	}

	fn stop(&mut self) {
		if let Some(mut child) = self.child.take() {
			let _ = child.kill();
			let _ = child.wait();
		}
	}

	fn running(&self) -> bool {
		self.child.is_some()
	}
}

fn strip_ansi(line: &str) -> String {
	let mut out = String::with_capacity(line.len());
	let mut chars = line.chars().peekable();
	while let Some(c) = chars.next() {
		if c == '\u{1b}' && chars.peek() == Some(&'[') {
			chars.next();
			for c in chars.by_ref() {
				if c.is_ascii_alphabetic() {
					break;
				}
			}
		} else {
			out.push(c);
		}
	}
	out
}

fn log(message: &str) {
	println!("[iniaku] {}", message);
}

fn now() -> u64 {
	SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

// ---------------------------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------------------------

fn usage() -> ! {
	println!("iniaku-miner {} — RandomX (CPU) + ProgPoW (GPU) for epic.iniaku.my.id", VERSION);
	println!("usage: iniaku-miner [-c iniaku-miner.json] | --list-gpus | --version");
	std::process::exit(0);
}

fn main() {
	// CUDA numbers GPUs fastest-first by default; PCI bus order matches OpenCL, nvidia-smi and the
	// "devices" numbers (xmrig-cuda and quantus-iniaku inherit it).
	// tominer (Pearl) refuses pause/resume within 10 s of the last one; we switch on every block turn
	std::env::set_var("TOMINER_PAUSE_COOLDOWN_MS", "0");
	if std::env::var_os("CUDA_DEVICE_ORDER").is_none() {
		std::env::set_var("CUDA_DEVICE_ORDER", "PCI_BUS_ID");
	}
	let base = std::env::current_exe()
		.ok()
		.and_then(|p| p.parent().map(Path::to_path_buf))
		.unwrap_or_else(|| PathBuf::from("."));

	let mut config_path = base.join("iniaku-miner.json");
	let mut args = std::env::args().skip(1);
	while let Some(arg) = args.next() {
		match arg.as_str() {
			"-c" | "--config" => config_path = PathBuf::from(args.next().unwrap_or_else(|| usage())),
			"-V" | "--version" => {
				println!("iniaku-miner {}", VERSION);
				return;
			}
			"--list-gpus" => {
				// Same detection as "devices": "all"; INIAKU_OCL_PLATFORM / opencl-platform respected.
				let platform = std::env::var("INIAKU_OCL_PLATFORM").map(Value::String).unwrap_or(Value::Null);
				match detect_gpus(&platform) {
					Ok((n, label)) => println!("{} GPU(s) on {} -> \"devices\": {:?}", n, label, (0..n as u32).collect::<Vec<_>>()),
					Err(e) => println!("could not list GPUs: {}", e),
				}
				return;
			}
			_ => usage(),
		}
	}

	log(&format!("iniaku-miner {} — RandomX on the CPU + ProgPoW on the GPU, pool epic.iniaku.my.id", VERSION));

	let mut config = match load_config(&config_path) {
		Ok(c) => c,
		Err(e) => {
			log(&format!("config error: {}", e));
			std::process::exit(1);
		}
	};
	// Inherited by the epic-miner processes (ProgPoW and Cuckoo lanes).
	match platform_env(&config.gpu.opencl_platform) {
		Some(p) => {
			std::env::set_var("INIAKU_OCL_PLATFORM", &p);
			log(&format!("GPU: OpenCL platform {} (from opencl_platform)", p));
		}
		None => std::env::remove_var("INIAKU_OCL_PLATFORM"),
	}
	// "devices": [..] with numbers this computer does not have (e.g. [1, 2, 3, 4] on 4 GPUs,
	// which are 0-3): drop those, so the engines do not fail on a missing GPU.
	if config.gpu.enabled && !config.gpu.devices.is_empty() {
		if let Ok((n, label)) = detect_gpus(&config.gpu.opencl_platform) {
			if n > 0 && config.gpu.devices.iter().any(|d| *d as usize >= n) {
				let (keep, gone): (Vec<u32>, Vec<u32>) = config.gpu.devices.iter().copied().partition(|d| (*d as usize) < n);
				log(&format!(
					"GPU: this computer has {} GPU(s) on {}, numbered 0-{}; GPU {:?} does not exist and is skipped. Use \"devices\": \"all\" for every GPU",
					n, label, n - 1, gone
				));
				config.gpu.devices = keep;
			}
		}
	}
	// "devices": "all" (default): every GPU on the platform the engines use.
	if config.gpu.enabled && config.gpu.devices.is_empty() {
		match detect_gpus(&config.gpu.opencl_platform) {
			Ok((n, label)) if n > 0 => {
				config.gpu.devices = (0..n as u32).collect();
				log(&format!("GPU: found {} GPU(s) on {}", n, label));
			}
			Ok((_, label)) => {
				config.gpu.devices = vec![0];
				log(&format!("GPU: no GPU found on {}, trying GPU 0 (set gpu.devices or gpu.enabled=false)", label));
			}
			Err(e) => {
				config.gpu.devices = vec![0];
				log(&format!("GPU: could not list GPUs ({}), using GPU 0; set gpu.devices, e.g. [0, 1, 2]", e));
			}
		}
	}

	let cpu_dir = base.join("cpu");
	let gpu_dir = base.join("gpu");
	let mut gpu_driver = String::from("opencl");
	let gpu_stats = Arc::new(Mutex::new(GpuStats { waiting: true, ..Default::default() }));
	let cuckoo_stats = Arc::new(Mutex::new(GpuStats { waiting: true, ..Default::default() }));
	let cpu_stats = Arc::new(Mutex::new(CpuStats::default()));

	let mut engines: Vec<Engine> = vec![];

	if config.cpu.enabled {
		let cfg = write_cpu_config(&config, &cpu_dir).unwrap_or_else(|e| {
			log(&format!("cpu: {}", e));
			std::process::exit(1)
		});
		let mut args = vec!["-c".to_string(), cfg.display().to_string()];
		if config.cpu.threads > 0 {
			args.push(format!("--threads={}", config.cpu.threads));
		}
		args.extend(config.cpu.extra_args.iter().cloned());
		engines.push(Engine::new("CPU", cpu_dir.clone(), cpu_dir.join(format!("xmrig{}", EXE)), args));
		log(&format!("CPU: RandomX as {}.{}-cpu{}", short(&config.wallet), config.worker,
			if config.cpu.fallback.is_some() { " (+ fallback pool between RandomX turns)" } else { "" }));
	}

	if config.gpu.enabled {
		gpu_driver = resolve_gpu_driver(&config, &base);
		// CUDA numbers GPUs fastest-first by default; PCI order matches the OpenCL numbering of "devices".
		std::env::set_var("CUDA_DEVICE_ORDER", "PCI_BUS_ID");
		let cfg = write_gpu_config(&config, &gpu_dir, &gpu_driver).unwrap_or_else(|e| {
			log(&format!("gpu: {}", e));
			std::process::exit(1)
		});
		let args = vec!["-c".to_string(), cfg.display().to_string(), "--region".to_string(), config.region.clone()];
		let program = if gpu_driver == "cuda" {
			cuda_engine(&base)
		} else {
			gpu_dir.join(format!("epic-miner{}", EXE))
		};
		engines.push(Engine::new("GPU", gpu_dir.clone(), program, args));
		log(&format!("GPU: ProgPoW as {}.{}-gpu, {}{} device(s) {:?}", short(&config.wallet), config.worker,
			gpu_driver, if config.gpu.driver == "auto" { " (auto)" } else { "" }, config.gpu.devices));

		if config.gpu.cuckoo {
			let cuckoo_dir = base.join("gpu-cuckoo");
			let plugin_dir = gpu_dir.join("plugins");
			if plugin_dir.join("ocl_cuckatoo.cuckooplugin").exists() {
				match write_cuckoo_config(&config, &cuckoo_dir, &plugin_dir) {
					Ok(cfg) => {
						let args = vec!["-c".to_string(), cfg.display().to_string(), "--region".to_string(), config.region.clone()];
						engines.push(Engine::new("CUCKOO", cuckoo_dir, gpu_dir.join(format!("epic-miner{}", EXE)), args));
						log(&format!("GPU: Cuckoo (C19, OpenCL) as {}.{}-cuckoo during the Cuckoo turns", short(&config.wallet), config.worker));
					}
					Err(e) => log(&format!("cuckoo: {} (Cuckoo turns skipped)", e)),
				}
			} else {
				log("cuckoo: gpu/plugins/ocl_cuckatoo.cuckooplugin missing (Cuckoo turns skipped)");
			}
		}
	}

	// GPU outside the ProgPoW turn: Pearl (tominer) when "pearl-wallet" is set, else XMRig /
	// quantus-iniaku on gpu.fallback; paused during the Epic ProgPoW/Cuckoo turns.
	let pearl = if config.gpu.enabled { config.pearl_wallet.clone() } else { None };
	if pearl.is_some() && config.gpu.fallback.is_some() {
		log("gpu: \"pearl-wallet\" is set, gpu.fallback is not used (the GPU mines Pearl between Epic turns)");
	}
	let gpu2_enabled = config.gpu.enabled && (pearl.is_some() || config.gpu.fallback.is_some());
	let token = format!("{:x}{:x}", SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0), std::process::id());
	let gpu2_stats = Arc::new(Mutex::new(CpuStats::default()));
	if let Some(pw) = &pearl {
		// Pearl (PRL) on our pool: tominer (CUDA on NVIDIA RTX 20+, HIP on AMD RX 6000+)
		let gpu2_dir = base.join("gpu2");
		let _ = fs::create_dir_all(&gpu2_dir);
		let mut args = vec![
			"-o".to_string(), config.pearl_url.clone(),
			"-u".to_string(), pw.clone(),
			"-w".to_string(), config.worker.clone(),
			"-a".to_string(), format!("127.0.0.1:{}", GPU2_API_PORT),
			"--api-key".to_string(), token.clone(),
			"--api-control".to_string(), "pause".to_string(),
		];
		// Same GPUs as Epic: the numbers in "devices" (CUDA in PCI bus order, see CUDA_DEVICE_ORDER)
		if !config.gpu.devices.is_empty() {
			args.push("-d".to_string());
			args.push(config.gpu.devices.iter().map(|d| d.to_string()).collect::<Vec<_>>().join(","));
		}
		engines.push(Engine::new("GPU2", gpu2_dir, gpu_dir.join(format!("tominer{}", EXE)), args));
		log(&format!("GPU2: Pearl (PRL) on {} between ProgPoW/Cuckoo turns, worker {} (no miner fee)", config.pearl_url, config.worker));
	} else if gpu2_enabled {
		let gpu2_dir = base.join("gpu2");
		let fb = config.gpu.fallback.as_ref().unwrap();
		let algo = fb.get("algo").and_then(Value::as_str).unwrap_or("kawpow");
		if algo == "quantus" || algo == "qpow" {
			// Quantus (QTC): our quantus-iniaku engine (official Quantus engines + LuckyPool stratum)
			let _ = fs::create_dir_all(&gpu2_dir);
			let url = fb["url"].as_str().unwrap_or("").trim_start_matches("stratum+tcp://").to_string();
			let mut args = vec![
				"-o".to_string(), url,
				"-u".to_string(), fb["user"].as_str().unwrap_or("").to_string(),
				"-p".to_string(), fb.get("pass").and_then(Value::as_str).unwrap_or("x").to_string(),
				format!("--api-port={}", GPU2_API_PORT),
				format!("--api-token={}", token),
				"--paused".to_string(),
			];
			let cuda = match config.gpu.fallback_backend.as_str() {
				"cuda" => true,
				"opencl" => false,
				_ => nvidia_present(),
			};
			if cuda {
				args.push("--cuda-gpu".to_string());
			}
			// Same GPUs as Epic: the numbers in "devices" on epic-miner's OpenCL platform (CUDA in PCI
			// bus order, see CUDA_DEVICE_ORDER in main). "all" = every GPU. Before 1.0.13 only a GPU
			// COUNT was passed, so Quantus took the first card(s) and only one GPU with "all".
			if !config.gpu.devices.is_empty() {
				let ids = config.gpu.devices.iter().map(|d| d.to_string()).collect::<Vec<_>>().join(",");
				args.push(format!("--gpu-ids={}", ids));
				let platform = platform_env(&config.gpu.opencl_platform)
					.or_else(|| detect_gpus(&config.gpu.opencl_platform).ok().map(|(_, label)| label));
				if let Some(p) = platform {
					args.push(format!("--opencl-platform={}", p));
				}
			}
			engines.push(Engine::new("GPU2", gpu2_dir, gpu_dir.join(format!("quantus-iniaku{}", EXE)), args));
		} else {
			let (cfg, extra) = write_gpu2_config(&config, &gpu2_dir, &cpu_dir, &token).unwrap_or_else(|e| {
				log(&format!("gpu: {}", e));
				std::process::exit(1)
			});
			let mut args = vec!["-c".to_string(), cfg.display().to_string()];
			args.extend(extra);
			engines.push(Engine::new("GPU2", gpu2_dir, cpu_dir.join(format!("xmrig{}", EXE)), args));
		}
		log(&format!("GPU2: {} on {} between ProgPoW turns (1% fee on that time)",
			fb.get("algo").and_then(Value::as_str).unwrap_or("kawpow"), fb["url"].as_str().unwrap_or("?")));
	}

	let stop = Arc::new(AtomicBool::new(false));
	{
		let stop = stop.clone();
		let _ = ctrlc::set_handler(move || stop.store(true, Ordering::SeqCst));
	}

	let stats_for = |tag: &str| match tag {
		"GPU" => Some(gpu_stats.clone()),
		"CUCKOO" => Some(cuckoo_stats.clone()),
		_ => None,
	};
	for engine in engines.iter_mut() {
		engine.start(stats_for(engine.tag));
	}

	let stats_path = base.join("stats.json");
	let mut last_summary = Instant::now();
	let mut gpu2_paused: Option<bool> = None;
	let mut last_assert = Instant::now();

	while !stop.load(Ordering::SeqCst) {
		thread::sleep(Duration::from_millis(500));

		for engine in engines.iter_mut() {
			engine.poll(stats_for(engine.tag));
		}

		if gpu2_enabled {
			// Pause the fallback while the Epic network is on the ProgPoW turn (and epic-miner runs).
			let gpu_running = engines.iter().any(|e| e.tag == "GPU" && e.running());
			let cuckoo_running = engines.iter().any(|e| e.tag == "CUCKOO" && e.running());
			let turn = gpu_stats.lock().unwrap().turn.clone();
			let want_paused = (gpu_running && turn == "progpow") || (cuckoo_running && turn == "cuckoo");
			let reassert = last_assert.elapsed() >= Duration::from_secs(10);
			if gpu2_paused != Some(want_paused) || reassert {
				last_assert = Instant::now();
				let ok = if pearl.is_some() {
					tominer_pause(GPU2_API_PORT, &token, want_paused)
				} else {
					xmrig_rpc(GPU2_API_PORT, &token, if want_paused { "pause" } else { "resume" })
				};
				if ok {
					if gpu2_paused != Some(want_paused) {
						log(&format!("GPU: {}", if want_paused { format!("{} turn -> epic.iniaku.my.id", if turn == "cuckoo" { "Cuckoo" } else { "ProgPoW" }) } else { format!("other turn -> {}", if pearl.is_some() { "Pearl" } else { "fallback pool" }) }));
					}
					gpu2_paused = Some(want_paused);
				} else {
					gpu2_paused = None;
				}
			}
		}

		// OpenCL engine keeps failing right after start on an NVIDIA rig (broken OpenCL ICD, driver
		// install without OpenCL, ...): switch to the CUDA engine once, when the driver is "auto".
		if gpu_driver == "opencl" && config.gpu.driver == "auto" && nvidia_present() && cuda_engine(&base).exists() {
			if let Some(e) = engines.iter_mut().find(|e| e.tag == "GPU" && e.gave_up) {
				match write_gpu_config(&config, &gpu_dir, "cuda") {
					Ok(_) => {
						log("GPU: the OpenCL engine did not start, switching ProgPoW to CUDA");
						gpu_driver = "cuda".into();
						e.program = cuda_engine(&base);
						e.gave_up = false;
						e.quick_exits = 0;
						e.restart_at = Some(Instant::now());
					}
					Err(err) => log(&format!("gpu: {}", err)),
				}
			}
		}

		if engines.iter().all(|e| e.gave_up) {
			log("nothing left running, exiting");
			std::process::exit(1);
		}

		if last_summary.elapsed() >= SUMMARY_EVERY {
			last_summary = Instant::now();
			if config.cpu.enabled {
				query_xmrig(CPU_API_PORT, None, &cpu_stats);
			}
			if gpu2_enabled {
				if pearl.is_some() {
					query_tominer(GPU2_API_PORT, &token, &gpu2_stats);
				} else {
					query_xmrig(GPU2_API_PORT, Some(&token), &gpu2_stats);
				}
			}
			let cpu = cpu_stats.lock().unwrap().clone();
			let gpu = gpu_stats.lock().unwrap().clone();
			let cpu_on = engines.iter().any(|e| e.tag == "CPU" && e.running());
			let gpu_on = engines.iter().any(|e| e.tag == "GPU" && e.running());

			let mut parts = vec![];
			if config.cpu.enabled {
				parts.push(format!("CPU RandomX {} ({}/{} shares){}", format_rate(cpu.hashrate), cpu.accepted,
					cpu.accepted + cpu.rejected, if cpu_on { "" } else { " [stopped]" }));
			}
			if config.gpu.enabled {
				parts.push(format!("GPU ProgPoW {} ({}/{} shares){}", format_rate(gpu.hashrate), gpu.accepted,
					gpu.accepted + gpu.rejected, if gpu_on { "" } else { " [stopped]" }));
			}
			let cuckoo = cuckoo_stats.lock().unwrap().clone();
			let cuckoo_on = engines.iter().any(|e| e.tag == "CUCKOO" && e.running());
			let cuckoo_enabled = engines.iter().any(|e| e.tag == "CUCKOO");
			if cuckoo_enabled {
				parts.push(format!("GPU Cuckoo {:.2} gps ({}/{} shares){}", cuckoo.hashrate, cuckoo.accepted,
					cuckoo.accepted + cuckoo.rejected, if cuckoo_on { "" } else { " [stopped]" }));
			}
			let gpu2 = gpu2_stats.lock().unwrap().clone();
			let gpu2_on = engines.iter().any(|e| e.tag == "GPU2" && e.running());
			if gpu2_enabled {
				parts.push(format!("GPU {} {} ({}/{} shares){}", if pearl.is_some() { "Pearl" } else { "fallback" }, format_rate(gpu2.hashrate), gpu2.accepted,
					gpu2.accepted + gpu2.rejected, if gpu2_on { "" } else { " [stopped]" }));
			}
			log(&format!("summary: {}", parts.join(" | ")));

			let stats = json!({
				"version": VERSION,
				"time": now(),
				"cpu": { "enabled": config.cpu.enabled, "running": cpu_on, "hashrate": cpu.hashrate,
					"accepted": cpu.accepted, "rejected": cpu.rejected, "pool": cpu.pool },
				"gpu": { "enabled": config.gpu.enabled, "running": gpu_on, "hashrate": gpu.hashrate,
					"accepted": gpu.accepted, "rejected": gpu.rejected, "devices": config.gpu.devices, "turn": gpu.turn },
				"gpu_cuckoo": { "enabled": cuckoo_enabled, "running": cuckoo_on, "gps": cuckoo.hashrate,
					"accepted": cuckoo.accepted, "rejected": cuckoo.rejected },
				"gpu_fallback": { "enabled": gpu2_enabled, "running": gpu2_on, "hashrate": gpu2.hashrate,
					"accepted": gpu2.accepted, "rejected": gpu2.rejected, "pool": gpu2.pool,
					"algo": if pearl.is_some() { "pearl" } else { config.gpu.fallback.as_ref().and_then(|f| f.get("algo")).and_then(Value::as_str).unwrap_or("kawpow") } },
			});
			let _ = fs::write(&stats_path, serde_json::to_string_pretty(&stats).unwrap());
		}
	}

	log("stopping");
	for engine in engines.iter_mut() {
		engine.stop();
	}
}

fn short(wallet: &str) -> String {
	if wallet.len() > 16 {
		format!("{}…{}", &wallet[..8], &wallet[wallet.len() - 6..])
	} else {
		wallet.to_string()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn gpu_waiting_line_clears_speed() {
		let s = Mutex::new(GpuStats::default());
		parse_gpu_line("[GPU] INFO Mining: ProgPow at 108713547 hps (hashes per second)", &s);
		assert_eq!(s.lock().unwrap().hashrate, 108713547.0);
		parse_gpu_line("[GPU] INFO Waiting for ProgPoW turn (network is mining RandomX now)", &s);
		assert_eq!(s.lock().unwrap().hashrate, 0.0);
		assert!(s.lock().unwrap().waiting);
		parse_gpu_line("[CUCKOO] INFO Mining: Cuck(at)oo at 12.50 gps (graphs per second)", &s);
		assert_eq!(s.lock().unwrap().hashrate, 12.5);
		parse_gpu_line("[CUCKOO] INFO Waiting for Cuckoo turn (network is mining ProgPow now; Cuckoo gets ~4% of blocks)", &s);
		assert_eq!(s.lock().unwrap().hashrate, 0.0);
	}

	fn devices(gpu: &str) -> Result<Vec<u32>, String> {
		let text = format!(r#"{{"wallet": "es1", "gpu": {}}}"#, gpu);
		serde_json::from_str::<Config>(&text).map(|c| c.gpu.devices).map_err(|e| e.to_string())
	}

	#[test]
	fn gpu_devices_forms() {
		let none = Vec::<u32>::new();
		assert_eq!(devices(r#"{}"#).unwrap(), none); // default = all
		for all in [r#""all""#, r#""ALL""#, r#""auto""#, r#""""#, r#""*""#, r#"["all"]"#, "null"] {
			assert_eq!(devices(&format!(r#"{{"devices": {}}}"#, all)).unwrap(), none, "{}", all);
		}
		let four = vec![0, 1, 2, 3];
		for form in [r#"[0, 1, 2, 3]"#, r#""0,1,2,3""#, r#""0, 1, 2, 3""#, r#""0 1 2 3""#, r#""0;1;2;3""#, r#"["0","1","2","3"]"#, r#""0-3""#, r#""[0,1,2,3]""#, r#"["0,1", 2, "3"]"#, r#"[0, 1, 1, 2, 3]"#] {
			assert_eq!(devices(&format!(r#"{{"devices": {}}}"#, form)).unwrap(), four, "{}", form);
		}
		assert_eq!(devices(r#"{"devices": [0, 2]}"#).unwrap(), vec![0, 2]);
		assert_eq!(devices(r#"{"devices": 2}"#).unwrap(), vec![2]);
		assert_eq!(devices(r#"{"devices": "2"}"#).unwrap(), vec![2]);
		for bad in [r#""two""#, r#"[-1]"#, r#"[1.5]"#, r#""3-1""#, r#"{"a": 1}"#, r#"[true]"#, r#"[99]"#] {
			assert!(devices(&format!(r#"{{"devices": {}}}"#, bad)).is_err(), "{}", bad);
		}
	}
}
