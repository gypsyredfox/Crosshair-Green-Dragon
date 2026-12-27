"""Compiles src/replay/nv12.hlsl into nv12.cso with the compiler that comes with Windows (d3dcompiler_47.dll).
Run it after editing the .hlsl; the program embeds the .cso, so it compiles nothing at run time."""
import ctypes, pathlib, sys

D = pathlib.Path(__file__).resolve().parent.parent / "src" / "replay"
src = (D / "nv12.hlsl").read_bytes()
dll = ctypes.WinDLL("d3dcompiler_47")


def blob(p):
    vt = ctypes.cast(ctypes.cast(p, ctypes.POINTER(ctypes.c_void_p))[0], ctypes.POINTER(ctypes.c_void_p))
    ptr = ctypes.WINFUNCTYPE(ctypes.c_void_p, ctypes.c_void_p)(vt[3])(p)
    n = ctypes.WINFUNCTYPE(ctypes.c_size_t, ctypes.c_void_p)(vt[4])(p)
    return ctypes.string_at(ptr, n)


code, err = ctypes.c_void_p(), ctypes.c_void_p()
hr = dll.D3DCompile(src, ctypes.c_size_t(len(src)), b"nv12.hlsl", None, None, b"main", b"cs_5_0", (1 << 15) | (1 << 11), 0, ctypes.byref(code), ctypes.byref(err))
if err.value:
    print(blob(err).decode(errors="replace"))
if hr:
    sys.exit("falhou: %#x" % (hr & 0xFFFFFFFF))
(D / "nv12.cso").write_bytes(blob(code))
print("nv12.cso", len(blob(code)), "bytes")
