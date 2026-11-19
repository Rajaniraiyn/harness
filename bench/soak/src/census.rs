//! Own-process census: memory counters, heaps, handles by object type, threads (start
//! address → symbol, description), and dbghelp symbolization.

use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;

type Handle = *mut c_void;

#[repr(C)]
#[derive(Default)]
struct ProcessMemoryCountersEx {
    cb: u32,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
    private_usage: usize,
}

#[repr(C)]
#[derive(Default)]
struct HeapSummary {
    cb: u32,
    allocated: usize,
    committed: usize,
    reserved: usize,
    max_reserve: usize,
}

#[repr(C)]
struct ThreadEntry32 {
    size: u32,
    usage: u32,
    tid: u32,
    owner_pid: u32,
    base_pri: i32,
    delta_pri: i32,
    flags: u32,
}

#[repr(C)]
struct MemoryBasicInformation {
    base: *mut c_void,
    alloc_base: *mut c_void,
    alloc_protect: u32,
    partition: u16,
    region_size: usize,
    state: u32,
    protect: u32,
    kind: u32,
}

#[repr(C)]
struct SymbolInfoW {
    size_of_struct: u32,
    type_index: u32,
    reserved: [u64; 2],
    index: u32,
    size: u32,
    mod_base: u64,
    flags: u32,
    value: u64,
    address: u64,
    register: u32,
    scope: u32,
    tag: u32,
    name_len: u32,
    max_name_len: u32,
    name: [u16; 512],
}

#[repr(C)]
struct ImagehlpLineW64 {
    size_of_struct: u32,
    key: *mut c_void,
    line: u32,
    file: *const u16,
    address: u64,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> Handle;
    fn GetCurrentProcessId() -> u32;
    fn GetProcessHandleCount(p: Handle, n: *mut u32) -> i32;
    fn K32GetProcessMemoryInfo(p: Handle, c: *mut ProcessMemoryCountersEx, cb: u32) -> i32;
    fn GetProcessHeaps(n: u32, out: *mut Handle) -> u32;
    fn HeapSummary(h: Handle, flags: u32, s: *mut HeapSummary) -> i32;
    fn GetProcessHeap() -> Handle;
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> Handle;
    fn Thread32First(s: Handle, e: *mut ThreadEntry32) -> i32;
    fn Thread32Next(s: Handle, e: *mut ThreadEntry32) -> i32;
    fn OpenThread(access: u32, inherit: i32, tid: u32) -> Handle;
    fn CloseHandle(h: Handle) -> i32;
    fn GetThreadDescription(h: Handle, out: *mut *mut u16) -> i32;
    fn LocalFree(p: *mut c_void) -> *mut c_void;
    fn VirtualQuery(a: *const c_void, m: *mut MemoryBasicInformation, n: usize) -> usize;
}
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(class: u32, info: *mut u8, len: u32, ret: *mut u32) -> i32;
    fn NtQueryObject(h: Handle, class: u32, info: *mut u8, len: u32, ret: *mut u32) -> i32;
    fn NtQueryInformationThread(h: Handle, class: u32, info: *mut c_void, len: u32, ret: *mut u32)
    -> i32;
}
#[link(name = "dbghelp")]
unsafe extern "system" {
    fn SymSetOptions(o: u32) -> u32;
    fn SymInitializeW(p: Handle, path: *const u16, invade: i32) -> i32;
    fn SymRefreshModuleList(p: Handle) -> i32;
    fn SymFromAddrW(p: Handle, a: u64, disp: *mut u64, s: *mut SymbolInfoW) -> i32;
    fn SymGetLineFromAddrW64(p: Handle, a: u64, disp: *mut u32, l: *mut ImagehlpLineW64) -> i32;
}

/// Scalar counters.
#[derive(Debug, Clone, Copy, Default)]
pub struct Counters {
    pub private: usize,
    pub ws: usize,
    pub handles: u32,
    pub threads: usize,
    /// Process default heap: allocated / committed.
    pub heap_alloc: usize,
    pub heap_commit: usize,
    /// All heaps (count, allocated, committed).
    pub heaps: usize,
    pub heaps_alloc: usize,
    pub heaps_commit: usize,
    /// Private committed memory not inside any heap segment we can attribute
    /// (private minus heap commit), approximate.
    pub other_commit: usize,
}

pub fn counters() -> Counters {
    let mut c = Counters::default();
    // SAFETY: plain out-params.
    unsafe {
        let p = GetCurrentProcess();
        let mut m = ProcessMemoryCountersEx {
            cb: std::mem::size_of::<ProcessMemoryCountersEx>() as u32,
            ..Default::default()
        };
        K32GetProcessMemoryInfo(p, &raw mut m, m.cb);
        c.private = m.private_usage;
        c.ws = m.working_set_size;
        GetProcessHandleCount(p, &raw mut c.handles);
        let mut hs = [std::ptr::null_mut(); 64];
        let n = GetProcessHeaps(64, hs.as_mut_ptr()) as usize;
        c.heaps = n;
        let def = GetProcessHeap();
        for &h in &hs[..n.min(64)] {
            let mut s = HeapSummary {
                cb: std::mem::size_of::<HeapSummary>() as u32,
                ..Default::default()
            };
            if HeapSummary(h, 0, &raw mut s) != 0 {
                c.heaps_alloc += s.allocated;
                c.heaps_commit += s.committed;
                if h == def {
                    c.heap_alloc = s.allocated;
                    c.heap_commit = s.committed;
                }
            }
        }
    }
    c.threads = threads_raw().len();
    c.other_commit = c.private.saturating_sub(c.heaps_commit);
    c
}

/// Per-heap (handle, allocated, committed).
pub fn heaps() -> Vec<(usize, usize, usize)> {
    let mut out = Vec::new();
    // SAFETY: plain out-params.
    unsafe {
        let mut hs = [std::ptr::null_mut(); 64];
        let n = GetProcessHeaps(64, hs.as_mut_ptr()) as usize;
        for &h in &hs[..n.min(64)] {
            let mut s = HeapSummary {
                cb: std::mem::size_of::<HeapSummary>() as u32,
                ..Default::default()
            };
            if HeapSummary(h, 0, &raw mut s) != 0 {
                out.push((h as usize, s.allocated, s.committed));
            }
        }
    }
    out
}

/// Private committed regions by allocation base: (base, committed bytes, protect).
pub fn private_regions() -> BTreeMap<usize, (usize, u32)> {
    const MEM_COMMIT: u32 = 0x1000;
    const MEM_PRIVATE: u32 = 0x20000;
    let mut out = BTreeMap::new();
    let mut a: usize = 0;
    loop {
        let mut m: MemoryBasicInformation = unsafe { std::mem::zeroed() };
        // SAFETY: out-param.
        let r = unsafe {
            VirtualQuery(
                a as *const c_void,
                &raw mut m,
                std::mem::size_of::<MemoryBasicInformation>(),
            )
        };
        if r == 0 {
            break;
        }
        if m.state == MEM_COMMIT && m.kind == MEM_PRIVATE {
            let e = out.entry(m.alloc_base as usize).or_insert((0, m.protect));
            e.0 += m.region_size;
        }
        let next = (m.base as usize).wrapping_add(m.region_size);
        if next <= a {
            break;
        }
        a = next;
    }
    out
}

fn threads_raw() -> Vec<u32> {
    const TH32CS_SNAPTHREAD: u32 = 4;
    let mut v = Vec::new();
    // SAFETY: toolhelp snapshot walk.
    unsafe {
        let pid = GetCurrentProcessId();
        let s = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if s as isize == -1 {
            return v;
        }
        let mut e = ThreadEntry32 {
            size: std::mem::size_of::<ThreadEntry32>() as u32,
            usage: 0,
            tid: 0,
            owner_pid: 0,
            base_pri: 0,
            delta_pri: 0,
            flags: 0,
        };
        let mut ok = Thread32First(s, &raw mut e);
        while ok != 0 {
            if e.owner_pid == pid {
                v.push(e.tid);
            }
            ok = Thread32Next(s, &raw mut e);
        }
        CloseHandle(s);
    }
    v
}

/// Threads: tid → (start address, description).
pub fn threads() -> BTreeMap<u32, (usize, String)> {
    const THREAD_QUERY_INFORMATION: u32 = 0x40;
    const THREAD_QUERY_LIMITED_INFORMATION: u32 = 0x800;
    let mut out = BTreeMap::new();
    for tid in threads_raw() {
        // SAFETY: handle use / out-params.
        unsafe {
            let h = OpenThread(
                THREAD_QUERY_INFORMATION | THREAD_QUERY_LIMITED_INFORMATION,
                0,
                tid,
            );
            if h.is_null() {
                continue;
            }
            let mut start: usize = 0;
            NtQueryInformationThread(
                h,
                9,
                (&raw mut start).cast(),
                std::mem::size_of::<usize>() as u32,
                std::ptr::null_mut(),
            );
            let mut d: *mut u16 = std::ptr::null_mut();
            let mut name = String::new();
            if GetThreadDescription(h, &raw mut d) >= 0 && !d.is_null() {
                let mut n = 0;
                while *d.add(n) != 0 {
                    n += 1;
                }
                name = String::from_utf16_lossy(std::slice::from_raw_parts(d, n));
                LocalFree(d.cast());
            }
            CloseHandle(h);
            out.insert(tid, (start, name));
        }
    }
    out
}

/// Own handles: value → object type index.
pub fn handles() -> BTreeMap<usize, u16> {
    let mut buf = vec![0u8; 1 << 22];
    loop {
        let mut ret = 0;
        // SAFETY: valid buffer.
        let st = unsafe {
            NtQuerySystemInformation(64, buf.as_mut_ptr(), buf.len() as u32, &raw mut ret)
        };
        if st == 0xC000_0004_u32 as i32 {
            let len = buf.len() * 2;
            buf.resize(len, 0);
            continue;
        }
        if st < 0 {
            return BTreeMap::new();
        }
        break;
    }
    let pid = unsafe { GetCurrentProcessId() } as usize;
    let n = usize::from_le_bytes(buf[0..8].try_into().expect("8"));
    let mut out = BTreeMap::new();
    for i in 0..n {
        let e = &buf[16 + i * 40..16 + (i + 1) * 40];
        let owner = usize::from_le_bytes(e[8..16].try_into().expect("8"));
        if owner == pid {
            let value = usize::from_le_bytes(e[16..24].try_into().expect("8"));
            let ty = u16::from_le_bytes(e[30..32].try_into().expect("2"));
            out.insert(value, ty);
        }
    }
    out
}

/// Type name of one of our handles.
pub fn handle_type_name(h: usize) -> String {
    let mut buf = vec![0u8; 4096];
    let mut ret = 0;
    // SAFETY: valid buffer; type information never blocks.
    let st = unsafe { NtQueryObject(h as Handle, 2, buf.as_mut_ptr(), 4096, &raw mut ret) };
    if st < 0 {
        return format!("?{st:x}");
    }
    let len = u16::from_le_bytes([buf[0], buf[1]]) as usize / 2;
    let ptr = usize::from_le_bytes(buf[8..16].try_into().expect("8")) as *const u16;
    // SAFETY: the UNICODE_STRING points into `buf`.
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(ptr, len) })
}

/// Type-index → name map built from a handle set.
pub fn type_names(h: &BTreeMap<usize, u16>) -> HashMap<u16, String> {
    let mut m = HashMap::new();
    for (&v, &t) in h {
        m.entry(t).or_insert_with(|| handle_type_name(v));
    }
    m
}

pub struct Symbols {
    cache: HashMap<usize, String>,
}

impl Symbols {
    pub fn new() -> Self {
        // SAFETY: dbghelp init for our own process.
        unsafe {
            SymSetOptions(0x2 | 0x4 | 0x10);
            let dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.to_string_lossy().into_owned()))
                .unwrap_or_default();
            let w: Vec<u16> = dir.encode_utf16().chain([0]).collect();
            SymInitializeW(GetCurrentProcess(), w.as_ptr(), 1);
        }
        Self {
            cache: HashMap::new(),
        }
    }

    pub fn refresh(&mut self) {
        // SAFETY: own process.
        unsafe { SymRefreshModuleList(GetCurrentProcess()) };
    }

    pub fn name(&mut self, a: usize) -> String {
        if let Some(s) = self.cache.get(&a) {
            return s.clone();
        }
        let s = Self::resolve(a);
        self.cache.insert(a, s.clone());
        s
    }

    fn resolve(a: usize) -> String {
        // SAFETY: out-params sized as dbghelp expects.
        unsafe {
            let mut si: SymbolInfoW = std::mem::zeroed();
            si.size_of_struct = 88;
            si.max_name_len = 511;
            let mut disp = 0u64;
            if SymFromAddrW(GetCurrentProcess(), a as u64, &raw mut disp, &raw mut si) == 0 {
                return format!("{a:#x}");
            }
            let name = String::from_utf16_lossy(&si.name[..si.name_len.min(511) as usize]);
            let mut l: ImagehlpLineW64 = std::mem::zeroed();
            l.size_of_struct = std::mem::size_of::<ImagehlpLineW64>() as u32;
            let mut d32 = 0u32;
            if SymGetLineFromAddrW64(GetCurrentProcess(), a as u64, &raw mut d32, &raw mut l) != 0
                && !l.file.is_null()
            {
                let mut n = 0;
                while *l.file.add(n) != 0 {
                    n += 1;
                }
                let f = String::from_utf16_lossy(std::slice::from_raw_parts(l.file, n));
                let short = f
                    .rsplit(['\\', '/'])
                    .take(2)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("/");
                format!("{name} ({short}:{})", l.line)
            } else {
                format!("{name}+{disp:#x}")
            }
        }
    }
}

#[repr(C)]
struct ProcessHeapEntry {
    data: *mut c_void,
    cb_data: u32,
    cb_overhead: u8,
    region_index: u8,
    flags: u16,
    u: [u32; 6],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn HeapLock(h: Handle) -> i32;
    fn HeapUnlock(h: Handle) -> i32;
    fn HeapWalk(h: Handle, e: *mut ProcessHeapEntry) -> i32;
}

/// Default-heap walk: busy / free blocks by log2 size, regions, uncommitted ranges.
pub fn heap_walk(h: Handle) -> String {
    let mut busy = [(0u64, 0u64); 32];
    let mut free = [(0u64, 0u64); 32];
    let (mut regions, mut region_commit, mut region_uncommit, mut unc) = (0u64, 0u64, 0u64, 0u64);
    // SAFETY: walk under the heap lock; no allocation in between.
    unsafe {
        let h = if h.is_null() { GetProcessHeap() } else { h };
        HeapLock(h);
        let mut e: ProcessHeapEntry = std::mem::zeroed();
        while HeapWalk(h, &raw mut e) != 0 {
            let sz = u64::from(e.cb_data);
            let c = (64 - sz.leading_zeros()).min(31) as usize;
            if e.flags & 1 != 0 {
                regions += 1;
                region_commit += u64::from(e.u[0]);
                region_uncommit += u64::from(e.u[1]);
            } else if e.flags & 2 != 0 {
                unc += sz;
            } else if e.flags & 4 != 0 {
                busy[c].0 += 1;
                busy[c].1 += sz;
            } else {
                free[c].0 += 1;
                free[c].1 += sz;
            }
        }
        HeapUnlock(h);
    }
    let mut s = format!(
        "regions {regions} committed {} KB uncommitted {} KB, uncommitted ranges {} KB\n",
        region_commit / 1024,
        region_uncommit / 1024,
        unc / 1024
    );
    for c in 0..32 {
        if busy[c].0 + free[c].0 > 0 {
            s.push_str(&format!(
                "  <{:>9} B: busy {:>6} ({:>7} KB)  free {:>6} ({:>7} KB)\n",
                1u64 << c,
                busy[c].0,
                busy[c].1 / 1024,
                free[c].0,
                free[c].1 / 1024
            ));
        }
    }
    s
}
