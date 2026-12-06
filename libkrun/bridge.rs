// Standalone, opt-in macOS launcher. ABI from the bundled libkrun's pinned libkrun.h.
use std::{
    env,
    ffi::{c_char, CStr, CString},
    fs::File,
    io::{self, Read},
    os::fd::AsRawFd,
    thread,
};

#[link(name = "krun")]
extern "C" {
    fn krun_create_ctx() -> i32;
    fn krun_set_vm_config(ctx: u32, cpus: u8, memory_mib: u32) -> i32;
    fn krun_set_kernel(
        ctx: u32,
        image: *const c_char,
        format: u32,
        initrd: *const c_char,
        cmd: *const c_char,
    ) -> i32;
    fn krun_add_vsock(ctx: u32, tsi_features: u32) -> i32;
    fn krun_add_vsock_port2(ctx: u32, port: u32, socket: *const c_char, listen: bool) -> i32;
    fn krun_add_disk3(
        ctx: u32,
        id: *const c_char,
        path: *const c_char,
        format: u32,
        ro: bool,
        direct_io: bool,
        sync_mode: u32,
    ) -> i32;
    fn krun_add_virtiofs3(
        ctx: u32,
        tag: *const c_char,
        path: *const c_char,
        shm_size: u64,
        ro: bool,
    ) -> i32;
    fn krun_add_virtio_console_default(ctx: u32, input: i32, out: i32, err: i32) -> i32;
    fn krun_get_last_error() -> *const c_char;
    fn krun_start_enter(ctx: u32) -> i32;
}
fn check(op: &str, status: i32) -> io::Result<i32> {
    if status < 0 {
        let detail = unsafe {
            let p = krun_get_last_error();
            if p.is_null() { None } else { CStr::from_ptr(p).to_str().ok() }
        };
        let os_err = io::Error::from_raw_os_error(-status);
        return Err(io::Error::other(match detail {
            Some(msg) if !msg.is_empty() => format!("{op}: {os_err} ({msg})"),
            _ => format!("{op}: {os_err}"),
        }));
    }
    Ok(status)
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args()
        .skip(1)
        .map(CString::new)
        .collect::<Result<_, _>>()?;
    let [socket, kernel, initrd, source @ ..] = args.as_slice() else {
        return Err(io::Error::other(
            "expected socket kernel initramfs [source]",
        ));
    };
    let cpus = env::var("PROTOTYPE_CPUS")
        .unwrap_or("2".into())
        .parse::<u8>()
        .ok()
        .filter(|n| (1..=2).contains(n))
        .ok_or_else(|| io::Error::other("expected 1 or 2 vCPUs"))?;
    let memory = env::var("PROTOTYPE_MEMORY_MIB").unwrap_or("512".into()).parse::<u32>()
        .ok().filter(|m| (256..=4096).contains(m)).ok_or_else(|| io::Error::other("invalid memory size"))?;
    // stdin is an ownership pipe. Losing the host tears down this VM.
    thread::spawn(|| {
        let _ = io::stdin().read(&mut [0u8]);
        std::process::exit(0);
    });
    let null = File::open("/dev/null")?;
    let mut cmd =
        String::from("console=hvc0 rdinit=/init panic=-1 quiet driver_async_probe=virtio-pci");
    if env::var("PROTOTYPE_MACHINE").as_deref() == Ok("1") { cmd.push_str(" prototype.machine=1"); }
    unsafe {
        let ctx = check("context", krun_create_ctx())? as u32;
        check("resources", krun_set_vm_config(ctx, cpus, memory))?;
        check(
            "console",
            krun_add_virtio_console_default(ctx, null.as_raw_fd(), 2, 2),
        )?;
        check("vsock without networking", krun_add_vsock(ctx, 0))?;
        check(
            "guest to host port",
            krun_add_vsock_port2(ctx, 4000, socket.as_ptr(), false),
        )?;
        if let Some(path) = source.first() {
            check(
                "read-only share",
                krun_add_virtiofs3(ctx, c"source".as_ptr(), path.as_ptr(), 0, true),
            )?;
            cmd.push_str(" prototype.source=1");
        }
        let sdk = env::var_os("PROTOTYPE_SDK_DISK");
        if let Some(path) = &sdk {
            let path = CString::new(path.as_encoded_bytes())?;
            check(
                "SDK disk",
                krun_add_disk3(ctx, c"sdk".as_ptr(), path.as_ptr(), 0, true, false, 2),
            )?;
            cmd.push_str(" prototype.sdk=1");
            if env::var("PROTOTYPE_IMAGE_ROOT").as_deref() == Ok("1") { cmd.push_str(" prototype.image_root=1"); }
        }
        if let Some(path) = env::var_os("PROTOTYPE_WORKSPACE_DISK") {
            let path = CString::new(path.as_encoded_bytes())?;
            let sync_mode = match env::var("PROTOTYPE_WORKSPACE_SYNC").as_deref() {
                Ok("0") => 0,
                _ => 2,
            };
            check(
                "workspace",
                krun_add_disk3(
                    ctx,
                    c"workspace".as_ptr(),
                    path.as_ptr(),
                    0,
                    false,
                    false,
                    sync_mode,
                ),
            )?;
            cmd.push_str(if sdk.is_some() {
                " prototype.workspace=vdb"
            } else {
                " prototype.workspace=vda"
            });
        }
        let cmd = CString::new(cmd)?;
        check(
            "raw arm64 kernel",
            krun_set_kernel(ctx, kernel.as_ptr(), 0, initrd.as_ptr(), cmd.as_ptr()),
        )?;
        check("enter", krun_start_enter(ctx))?;
    }
    Ok(())
}
