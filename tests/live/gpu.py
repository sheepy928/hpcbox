from pathlib import Path
import sys, os, json, socket, time

job_id = int(os.environ["SLURM_JOB_ID"])
assert job_id > 0 and int(os.environ["SLURM_CPUS_PER_TASK"]) == 1
assert Path.cwd() == Path("/work") and Path.home() == Path("/home/box")
assert not os.access("/work", os.W_OK)
assert socket.gethostname() == "hpcbox"
assert not Path("/run/munge").exists()
assert not any(Path("/run/hpcbox").iterdir()) and not Path("/tools/opencode").exists()
assert not any(
    k in os.environ
    for k in ("LAB_API_KEY", "GATEWAY_KEY", "OPENCODE_CONFIG_CONTENT", "OPENAI_API_KEY")
)
interfaces = [n for i, n in socket.if_nameindex()]
assert interfaces == ["lo"]
report = dict(
    slurm_id=job_id,
    cpus=int(os.environ["SLURM_CPUS_PER_TASK"]),
    hostname=socket.gethostname(),
    interfaces=interfaces,
    workspace_writable=False,
    broker_visible=False,
    agent_key_present=False,
    python=sys.version.split()[0],
)
# No GPU framework or network download. Execute a real kernel through libcuda.
import ctypes as C

devices = sorted(p.name for p in Path("/dev").glob("nvidia[0-9]*"))
print(
    "CUDA device files:",
    devices,
    "CUDA_VISIBLE_DEVICES:",
    os.environ.get("CUDA_VISIBLE_DEVICES"),
    flush=True,
)
assert len(devices) == 1
lib = C.CDLL("libcuda.so.1")
I, U, Q, P, S, Z = C.c_int, C.c_uint, C.c_uint64, C.c_void_p, C.c_char_p, C.c_size_t


def call(name, sig, *args):
    f = getattr(lib, name)
    f.restype = I
    f.argtypes = sig
    err = f(*args)
    if err:
        desc = S()
        lib.cuGetErrorString(err, C.byref(desc))
        raise RuntimeError((name, err, desc.value))


call("cuInit", [U], 0)
count = I()
call("cuDeviceGetCount", [P], C.byref(count))
assert count.value == 1, count.value
dev = I()
call("cuDeviceGet", [P, I], C.byref(dev), 0)
name = C.create_string_buffer(128)
call("cuDeviceGetName", [P, I, I], name, len(name), dev)
ver = I()
call("cuDriverGetVersion", [P], C.byref(ver))
print("CUDA hardware:", name.value.decode(), "driver API:", ver.value, flush=True)
ctx, mod, fn = P(), P(), P()
call("cuDevicePrimaryCtxRetain", [P, I], C.byref(ctx), dev)
call("cuCtxSetCurrent", [P], ctx)
ptx = b"""
.version 7.0
.target sm_75
.address_size 64
.visible .entry squares(.param .u64 dst)
{
    .reg .b32 %r<6>;
    .reg .b64 %rd<4>;
    ld.param.u64 %rd1, [dst];
    mov.u32 %r1, %ctaid.x;
    mov.u32 %r2, %ntid.x;
    mov.u32 %r3, %tid.x;
    mad.lo.u32 %r4, %r1, %r2, %r3;
    mad.lo.u32 %r5, %r4, %r4, 3;
    mul.wide.u32 %rd2, %r4, 4;
    add.s64 %rd3, %rd1, %rd2;
    st.global.u32 [%rd3], %r5;
    ret;
}
"""
call("cuModuleLoadData", [P, S], C.byref(mod), ptx)
call("cuModuleGetFunction", [P, P, S], C.byref(fn), mod, b"squares")
n = 4096
out = (U * n)()
dest = Q()
call("cuMemAlloc_v2", [P, Z], C.byref(dest), C.sizeof(out))
args = (P * 1)(C.addressof(dest))
call(
    "cuLaunchKernel",
    [P, U, U, U, U, U, U, U, P, P, P],
    fn,
    16,
    1,
    1,
    256,
    1,
    1,
    0,
    None,
    args,
    None,
)
call("cuCtxSynchronize", [])
call("cuMemcpyDtoH_v2", [P, Q, Z], out, dest, C.sizeof(out))
call("cuMemFree_v2", [Q], dest)
call("cuModuleUnload", [P], mod)
call("cuDevicePrimaryCtxRelease_v2", [I], dev)
assert list(out) == [i * i + 3 for i in range(n)]
report.update(
    kind="gpu",
    device=name.value.decode(),
    driver_api=ver.value,
    device_files=devices,
    device_count=count.value,
    visible=os.environ.get("CUDA_VISIBLE_DEVICES"),
    kernel="i*i+3",
    elements=n,
    checksum=sum(out),
    passed=True,
)
print(json.dumps(report, sort_keys=True), flush=True)
