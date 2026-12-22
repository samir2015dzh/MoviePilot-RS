#!/usr/bin/env python3
"""
从 Python 版导出图片代理契约（工单 #91）。

必须用 Python 仓的虚拟环境运行，只读 Python 仓，不访问外网：

    /path/to/MoviePilot/.venv/bin/python scripts/export_image_contract.py \\
        --python-repo /path/to/MoviePilot --output-dir contracts/image

输出：

- ``units.json``：公网地址判断与网段匹配、签名、允许名单与受信主机、站点与媒体服务器地址取主机、缩略图、GitHub 镜像、
  重定向目标、通知图片地址，以及换上固定解析结果后的首跳与重定向放行判断。
- ``formats.json``：Pillow 对各格式样本及其截断、改写变体的识别结果（完整校验与只读格式头两种）。变体只记录改法。
- ``api.json``：三个接口的响应、发往上游的请求与写入的缓存。上游换成按地址应答的脚本，解析结果固定。

地址、域名与密钥都是合成的。
"""

from __future__ import annotations

import argparse
import base64
import importlib.util
import io
import json
import os
import sys
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_image_contract.py"
SCRIPTS = Path(__file__).resolve().parent
SECRET = "synthetic-resource-secret"
PROXY = "http://proxy.example:7890"


def _load(name: str) -> Any:
    """按文件加载同目录的导出脚本（``-I`` 模式下脚本目录不在导入路径上）。"""
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)  # type: ignore[arg-type]
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


access_contract = _load("export_site_access_contract")
transfer = access_contract.transfer


# ---------------------------------------------------------------------------
# 样例：地址
# ---------------------------------------------------------------------------
ADDRESSES = [
    # 公网
    "8.8.8.8", "93.184.216.34", "1.1.1.1", "172.32.0.1", "192.0.0.9", "192.0.0.10", "192.0.1.1", "100.63.255.255", "100.128.0.0",
    "198.17.255.255", "198.20.0.0", "223.255.255.255", "2606:4700:4700::1111", "2001:4860:4860::8888", "2001:3::1", "2001:4:112::1",
    "2001:20::1", "2001:30::1", "2001:1::1", "2001:1::2", "::ffff:8.8.8.8", "64:ff9b::808:808",
    # 回环、内网、链路本地、元数据
    "127.0.0.1", "127.255.255.254", "0.0.0.0", "0.1.2.3", "10.0.0.1", "10.255.255.255", "172.16.0.1", "172.31.255.255", "192.168.1.5",
    "169.254.169.254", "169.254.0.1", "100.64.0.1", "100.100.100.200", "100.127.255.255", "168.63.129.16", "::1", "::", "fc00::1",
    "fd00:ec2::254", "fe80::1", "fec0::1",
    # 文档、测试、保留、组播
    "192.0.0.1", "192.0.0.170", "192.0.2.1", "198.18.0.1", "198.19.255.255", "198.51.100.7", "203.0.113.9", "240.0.0.1",
    "255.255.255.255", "224.0.0.1", "239.255.255.250", "2001:db8::1", "3fff::1", "100::1", "2001::1", "2001:2::1", "2001:10::1",
    "ff02::1", "ff0e::1", "4000::1", "8000::1",
    # 内嵌 IPv4
    "::ffff:127.0.0.1", "::ffff:10.0.0.1", "::ffff:169.254.169.254", "::ffff:100.64.0.1", "::ffff:192.0.0.9", "::127.0.0.1", "::a00:1",
    "::ffff:0:7f00:1", "64:ff9b::7f00:1", "64:ff9b::a9fe:a9fe", "64:ff9b::c0a8:105", "64:ff9b:1::1", "2002:7f00:1::1", "2002:808:808::1",
]
NETWORKS = [
    "198.18.0.0/15", " 10.0.0.0/8 ", "10.1.2.3/8", "192.168.1.5", "192.168.0.0/255.255.0.0", "192.168.0.0/0.0.255.255", "0.0.0.0/0",
    "0.0.0.0/0.0.0.0", "fd00::/8", "::/0", "fe80::1", "::ffff:0:0/96", "", "abc", "10.0.0.0/33", "10.0.0.0/-1", "10.0.0.0/", "10.0.0.0/8/8",
    "10.0.0.0/255.0.255.0", "10.0.0/8", "010.0.0.0/8", "10.0.0.0/08", "fd00::/129", "fd00::/ffff::", "10.0.0.0/+8",
]

# ---------------------------------------------------------------------------
# 样例：地址字符串
# ---------------------------------------------------------------------------
HOSTS = ["https://image.tmdb.org", "doubanio.com", "https://mirror.example:8443", "HTTP://Upper.Example", "path.example/x", "[fd00::5]:80"]
URLS = [
    "https://image.tmdb.org/t/p/w500/a.jpg", "https://IMAGE.TMDB.ORG/a.jpg", "https://sub.image.tmdb.org/a.jpg",
    "https://evilimage.tmdb.org/a.jpg", "https://image.tmdb.org.evil.example/a.jpg", "https://image.tmdb.org:443/a.jpg",
    "https://image.tmdb.org:8443/a.jpg", "https://image.tmdb.org./a.jpg", "https://img1.doubanio.com/a.webp?x=1#f", "http://doubanio.com",
    "https://mirror.example:8443/a", "https://mirror.example/a", "https://mirror.example:9443/a", "https://a.mirror.example:8443/a",
    "http://upper.example/a", "http://path.example/x", "ftp://doubanio.com/a", "//doubanio.com/a", "doubanio.com/a", "https:/doubanio.com/a",
    "https:///a", "https://", "", "javascript:alert(1)", "file:///etc/passwd", "data:image/png;base64,AA", "HTTPS://doubanio.com/a",
    "https://doubanio.com@evil.example/a", "https://user:pw@doubanio.com/a", "https://@doubanio.com/a", "https://doubanio.com:pw@evil.example/a",
    "https://evil.example\\.doubanio.com/a", "https://evil.example\\@doubanio.com/a", "https://doubanio.com\\@evil.example/a",
    "https:\\\\doubanio.com\\a", "https://evil.example%2f.doubanio.com/a", "https://evil.example%00.doubanio.com/a",
    "https://evil.example#.doubanio.com/a", "https://evil.example?.doubanio.com/a", "https://evil.example/.doubanio.com",
    "https://evil.example;.doubanio.com/a", "https://doubanio.com:abc/a", "https://doubanio.com:99999/a", "https://doubanio.com:/a",
    "https://doubanio.com:0/a", "https://[fd00::5]:80/a", "https://[fd00::5/a", "https://[::1]/a", "https://127.0.0.1/a",
    "https://doubanio.com/a b.jpg", "https://doubanio.com/\u6d77\u62a5.jpg", "https://\u4f8b\u5b50.example/a", "https://doubanio.com /a",
    " https://doubanio.com/a", "https://doubanio.com/a ", "https://doubanio.com/a\tb", "https://doubanio.com\n/a", "https://doub\nanio.com/a",
    "https://doubanio.com/a\r\nHost: evil.example", "https://doubanio.com/%0d%0aX: y", "https://doubanio.com/a;p?q", "https://doubanio.com?x=1",
    "https://192.168.1.5:8096/Items/1/Images/Primary?api_key=k", "http://192.168.1.5:8096", "http://192.168.1.5/a", "http://EMBY.lan:8096/a",
    "http://emby.lan/a", "http://emby.lan:9000/a", "http://sub.emby.lan:8096/a", "http://u@emby.lan:8096/a",
]
TRUSTED = [["192.168.1.5:8096", "emby.lan:8096"], ["192.168.1.5", "Emby.Lan"], ["[fd00::5]:80"], []]
SITE_ADDRESSES = [
    None, "", "  ", "pt.example", " PT.Example ", "https://PT.Example/", "http://pt.example:8080/index.php", "ftp://pt.example", "://x",
    "https://", "https://[", "https://user@pt.example/", "https://@pt.example", "pt.example:8443/a", "file://host/path", "//pt.example",
    "https://\u4f8b\u5b50.example", "https://[fd00::5]:8443/", "https://pt.example?x", "pt.example#a",
]
SERVER_HOSTS = [
    [], [{}], [None], [{"host": None, "play_host": ""}], [{"host": "192.168.1.5:8096"}], [{"host": " http://Emby.lan:8096/ ", "play_host": "https://play.example"}],
    [{"host": "emby.lan"}, {"host": "http://jellyfin.lan:8096/emby"}], [{"host": "ftp://emby.lan"}], [{"host": 8096}],
    [{"host": "http://[fd00::5"}, {"host": "emby.lan"}], [{"host": "http://user:pw@emby.lan:8096"}], [{"host": "http://"}],
    [{"host": "emby.lan", "play_host": True}], [{"host": ["a"]}],
]
SIGN_URLS = [
    "", "https://a.example/x.jpg", "http://192.168.1.5:8096/Items/1/Images/Primary?tag=t&api_key=k", "https://a.example/x.jpg#old",
    "https://a.example/x;p?q=1#mp_sig=1", "https://a.example", "https://a.example?", "https://a.example/?#", "ftp://a.example/x", "//a.example/x",
    "https:///x", "HTTPS://A.example/X", "https://a.example/\u6d77\u62a5.jpg", " https://a.example/x ", "https://a.example/a\nb",
]
SIG_CASES = [
    # 在签名后的地址上再改一处：(旧, 新)
    ("", ""), ("x.jpg", "y.jpg"), ("mp_purpose=image-proxy", "mp_purpose=wechat-notification-image"), ("mp_purpose=image-proxy", "mp_purpose="),
    ("&mp_purpose=image-proxy", ""), ("mp_sig=", "mp_sig=0"), ("mp_sig=", "mp_sig=&mp_old="), ("mp_sig=", "MP_SIG="), ("https://", "http://"),
    ("#", "?x=1#"), ("#", "#a=b&"), ("mp_purpose=image-proxy", "mp_purpose=image-proxy&mp_sig=00"), ("mp_purpose=image-proxy", "mp_purpose=image%2Dproxy"),
    ("mp_sig=", "mp_sig=%20"), ("mp_sig=", "mp_sig=\u00e9"), ("a.example", "A.example"),
]
EMBY = "http://emby.lan:8096/emby/Items/abc/Images/Primary"
THUMBNAILS = [
    (url, width, quality)
    for url in (
        EMBY, f"{EMBY}?tag=t&api_key=k", f"{EMBY}/0?maxWidth=200&quality=50", f"{EMBY}?MAXWIDTH=4000&Quality=95&tag=", f"{EMBY}?maxWidth=0&quality=0",
        f"{EMBY}?maxWidth=abc&quality=-1", f"{EMBY}?maxWidth=300&maxWidth=100&x=1", f"{EMBY}?maxWidth=99999999999999999999", f"{EMBY}?a=b+c%20d&e=%E6%B5%B7&f",
        "http://emby.lan/items/1/images/backdrop/12?x", "http://emby.lan/Items/1/Images/Thumb", "http://emby.lan/Items/1/Images/Logo",
        "http://emby.lan/Items/1/Images/Primary/x", "http://emby.lan/Items/1/2/Images/Primary", "http://emby.lan/Items/1/Images/Primary;p",
        "https://image.tmdb.org/t/p/w500/a.jpg?maxWidth=1", f"{EMBY}?", f"{EMBY}?&&a=1",
    )
    for width, quality in ((None, None), (400, None), (None, 80), (400, 80), (1, 0))
]
MIRRORS = [
    ("https://mirror.example/", url) for url in (
        "https://raw.githubusercontent.com/o/r/main/a.png", "https://raw.githubusercontent.com:443/o/r/a.png", "https://raw.githubusercontent.com:8443/a.png",
        "http://raw.githubusercontent.com/a.png", "https://avatars.githubusercontent.com/u/1?v=4", "https://avatars.githubusercontent.com/u/1",
        "https://user-images.githubusercontent.com/1/a.png", "https://github.com/o/r/blob/main/a.png?raw=true", "https://github.com/o/r/blob/main/a.png",
        "https://github.com/o/r/blob/main/a.png?raw=1", "https://github.com/o/r/raw/main/a.png?raw=true", "https://RAW.githubusercontent.com/a.png?RAW=x",
        "https://raw.githubusercontent.com/a.png?token=t", "https://raw.githubusercontent.com/a.png?token=", "https://user@raw.githubusercontent.com/a.png",
        "https://:pw@raw.githubusercontent.com/a.png", "https://@raw.githubusercontent.com/a.png", "https://raw.githubusercontent.com:x/a.png",
        "https://sub.raw.githubusercontent.com/a.png", "https://image.tmdb.org/a.png",
    )
] + [("", "https://raw.githubusercontent.com/a.png"), ("https://mirror.example///", "https://raw.githubusercontent.com/a.png")]
REDIRECTS = [
    ("https://a.example/x/y?z", location) for location in (
        None, "", "/b", "b", "?q=1", "#f", "//b.example/c", "https://b.example/c", "http://b.example", "ftp://b.example/c", "javascript:alert(1)",
        "file:///etc/passwd", "https://user@b.example/c", "https://user:pw@b.example/c", "https://@b.example/c", "https://", "https://[", "../../../b",
        "https://b.example\\@evil.example/c", "\\\\evil.example/c", "/\\evil.example/c", "https:/b.example", "b\nc", " https://b.example/c", "/a b",
        "https://b.example:x/c", "https://b.example/c#mp_sig=1",
    )
]
DOUBAN = "https://img1.doubanio.com/view/a.webp?x=1&y=\u6d77"
WECHAT = [
    (url, domain, prefix) for url, domain, prefix in (
        (DOUBAN, "https://mp.example", "/api/v1"), (DOUBAN, "mp.example/", "/api/v1/"), (DOUBAN, "http://mp.example:3000/sub", "/api/v1"),
        (DOUBAN, "", "/api/v1"), (DOUBAN, "  ", "/api/v1"), (f"  {DOUBAN} ", " https://mp.example ", "/api/v1"), (f"{DOUBAN}#old", "https://mp.example", "/api/v1"),
        ("https://doubanio.com./a", "https://mp.example", "/api/v1"), ("https://evildoubanio.com/a", "https://mp.example", "/api/v1"),
        ("https://doubanio.com.evil.example/a", "https://mp.example", "/api/v1"), ("https://doubanio.com@evil.example/a", "https://mp.example", "/api/v1"),
        ("ftp://doubanio.com/a", "https://mp.example", "/api/v1"), ("", "https://mp.example", "/api/v1"), ("/tmp/a.png", "https://mp.example", "/api/v1"),
        ("https://image.tmdb.org/a.jpg", "https://mp.example", "/api/v1"),
    )
]

#: 解析结果；未列出的主机解析失败
DNS = {
    "public.example": ["93.184.216.34"], "cdn.example": ["93.184.216.35", "2606:4700:4700::1111"], "internal.example": ["192.168.1.9"],
    "mixed.example": ["93.184.216.34", "127.0.0.1"], "fake.example": ["198.18.0.7"], "fakemix.example": ["198.18.0.7", "10.0.0.1"],
    "loop.example": ["::1"], "mapped.example": ["::ffff:169.254.169.254"], "nat64.example": ["64:ff9b::a9fe:a9fe"], "emby.lan": ["192.168.1.5"],
    "image.tmdb.org": ["93.184.216.36"], "img1.doubanio.com": ["93.184.216.37"], "raw.githubusercontent.com": ["93.184.216.38"],
    "mirror.example": ["93.184.216.39"], "evil.example": ["93.184.216.66"],
}
DECISION_URLS = [
    *(f"https://{host}/a.jpg" for host in ("public.example", "cdn.example", "internal.example", "mixed.example", "fake.example", "fakemix.example",
                                           "loop.example", "mapped.example", "nat64.example", "missing.example", "evil.example")),
    "http://emby.lan:8096/a", "http://emby.lan:9000/a", "http://127.0.0.1/a", "http://[::1]/a", "http://[::ffff:127.0.0.1]/a", "http://169.254.169.254/latest",
    "http://2130706433/a", "http://0x7f.1/a", "http://0177.0.0.1/a", "http://8.8.8.8/a", "http://localhost/a", "ftp://public.example/a",
]
ALLOW_ALL = sorted({*(h for h in DNS if h != "evil.example"), "missing.example", "127.0.0.1", "[::1]", "[::ffff:127.0.0.1]", "169.254.169.254", "2130706433",
                    "0x7f.1", "0177.0.0.1", "8.8.8.8", "localhost"})
DECISIONS = [
    {"url": url, "allowed": ALLOW_ALL, "ranges": ranges, "trusted": ["emby.lan:8096"], "sign": sign}
    for url in DECISION_URLS for ranges in ([], ["198.18.0.0/15"], ["bad"]) for sign in (False, True)
]


# ---------------------------------------------------------------------------
# 样例：图片
# ---------------------------------------------------------------------------
def without_times(content: bytes) -> bytes:
    """清零动图 AVIF 里的创建与修改时间，重复导出结果相同。"""
    out = bytearray(content)
    for kind in (b"mvhd", b"tkhd", b"mdhd"):
        start = out.index(kind) + 4
        size = 16 if out[start] == 1 else 8
        out[start + 4:start + 4 + size] = bytes(size)
    return bytes(out)


def make_samples() -> dict[str, bytes]:
    from PIL import Image, PngImagePlugin  # noqa: PLC0415

    def save(image: Any, fmt: str, **options: Any) -> bytes:
        buffer = io.BytesIO()
        image.save(buffer, fmt, **options)
        return buffer.getvalue()

    rgb = Image.new("RGB", (20, 14))
    rgb.putdata([((x * 13) % 256, (y * 17) % 256, (x * y) % 256) for y in range(14) for x in range(20)])
    rgba, gray, palette, one = rgb.convert("RGBA"), rgb.convert("L"), rgb.convert("P"), rgb.convert("1")
    rgba.putalpha(gray)
    small = rgb.resize((9, 5))
    frames = [rgb, rgb.rotate(180), Image.new("RGB", (20, 14), "red")]
    text = PngImagePlugin.PngInfo()
    text.add_text("Comment", "synthetic")
    text.add_text("Zip", "z" * 200, zip=True)
    text.add_itxt("Title", "\u6d77\u62a5", "zh", "\u6807\u9898")
    animated = {"save_all": True, "append_images": frames[1:], "duration": 100}
    return {
        "png": save(rgb, "PNG"), "png-rgba": save(rgba, "PNG"), "png-palette": save(palette, "PNG", transparency=3),
        "png-gray": save(gray, "PNG", transparency=5), "png-one": save(one, "PNG"), "png-text": save(rgb, "PNG", pnginfo=text, dpi=(72, 72)),
        "png-icc": save(rgb, "PNG", icc_profile=b"synthetic-profile" * 4), "apng": save(rgb, "PNG", **animated),
        "jpeg": save(rgb, "JPEG"), "jpeg-gray": save(gray, "JPEG"), "jpeg-progressive": save(rgb, "JPEG", progressive=True, dpi=(72, 72)),
        "jpeg-cmyk": save(rgb.convert("CMYK"), "JPEG"), "jpeg-icc": save(rgb, "JPEG", icc_profile=b"synthetic-profile" * 4, comment=b"c"),
        "mpo": save(rgb, "MPO", save_all=True, append_images=[small]),
        "gif": save(palette, "GIF"), "gif-gray": save(gray, "GIF"), "gif-animated": save(rgb, "GIF", **animated, loop=0, comment=b"c", transparency=1),
        "webp": save(rgb, "WEBP"), "webp-lossless": save(rgb, "WEBP", lossless=True), "webp-alpha": save(rgba, "WEBP"),
        "webp-animated": save(rgb, "WEBP", **animated), "webp-icc": save(rgb, "WEBP", icc_profile=b"synthetic-profile"),
        "bmp": save(rgb, "BMP"), "bmp-palette": save(palette, "BMP"), "bmp-one": save(one, "BMP"), "bmp-rgba": save(rgba, "BMP"),
        "ico-png": save(rgba, "ICO", sizes=[(16, 16), (8, 8)]), "ico-bmp": save(rgba, "ICO", sizes=[(16, 16), (8, 8)], bitmap_format="bmp"),
        "avif": save(rgb, "AVIF"), "avif-alpha": save(rgba, "AVIF"), "avif-animated": without_times(save(rgb, "AVIF", **animated)),
        "tiff": save(small, "TIFF"), "ppm": save(small, "PPM"), "tga": save(small, "TGA"), "pcx": save(small, "PCX"), "jp2": save(small, "JPEG2000"),
        "sgi": save(small, "SGI"), "dds": save(small, "DDS"), "im": save(small, "IM"), "xbm": save(one, "XBM"),
        "svg": b'<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>',
        "svg-xml": b'<?xml version="1.0"?><svg xmlns="http://www.w3.org/2000/svg"/>', "html": b"<!DOCTYPE html><script>alert(1)</script>",
        "html-gif": b"GIF89a<script>alert(1)</script>", "text": b"not an image", "json": b'{"error": "x"}', "empty": b"",
    }


#: 做截断与改写变体的样本
MUTATED = (
    "png", "png-text", "png-icc", "png-palette", "apng", "jpeg", "jpeg-icc", "jpeg-progressive", "gif", "gif-animated", "webp", "webp-lossless",
    "webp-alpha", "webp-animated", "bmp", "bmp-palette", "bmp-one", "ico-png", "ico-bmp", "avif", "avif-animated",
)


def variants(content: bytes) -> list[dict[str, Any]]:
    """截断到若干长度，并在文件头附近与若干间隔处逐字节改写。"""
    size = len(content)
    cuts = sorted({*range(0, min(64, size)), *(size * i // 16 for i in range(1, 16)), *range(max(0, size - 14), size)})
    out: list[dict[str, Any]] = [{"cut": n} for n in cuts]
    offsets = sorted({*range(min(72, size)), *range(72, size, max(1, size // 24))})
    out.extend({"at": at, "byte": value} for at in offsets for value in (0, 1, 0x7F, 0xFF) if content[at] != value)
    out.append({"append": base64.b64encode(b"<script>alert(1)</script>").decode()})
    return out


def mutate(content: bytes, change: dict[str, Any]) -> bytes:
    if "cut" in change:
        return content[: change["cut"]]
    if "at" in change:
        return content[: change["at"]] + bytes([change["byte"]]) + content[change["at"] + 1:]
    return content + base64.b64decode(change["append"])


def bomb(width: int, height: int) -> bytes:
    """只有文件头声明巨大尺寸的 PNG。"""
    import struct  # noqa: PLC0415
    import zlib  # noqa: PLC0415

    def chunk(kind: bytes, data: bytes) -> bytes:
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 0, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(b"\0")) + chunk(b"IEND", b""))


# ---------------------------------------------------------------------------
# 样例：接口
# ---------------------------------------------------------------------------
IMG, CACHE, NOTIFY = "/api/v1/system/img", "/api/v1/system/cache/image", "/api/v1/system/notification-image"
TMDB = "https://image.tmdb.org/t/p/w500/a.jpg"
PUBLIC = "https://public.example/a.png"
BASE_CONFIG: dict[str, Any] = {
    "domains": ["image.tmdb.org", "doubanio.com", "raw.githubusercontent.com"], "sites": [], "tmdb": "image.tmdb.org", "ranges": [], "servers": [],
    "github_proxy": "", "proxy": None, "global_cache": False,
}


def reply(status: int = 200, body: str | None = None, **headers: Any) -> dict[str, Any]:
    return {"status": status, "body": body, "headers": [[k.replace("_", "-"), v] for k, vs in headers.items()
                                                        for v in (vs if isinstance(vs, list) else [vs])]}


def img(url: str, proxy: str = "false", tag: str | None = None, **query: Any) -> dict[str, Any]:
    return {"path": f"{IMG}/{proxy}", "query": {"imgurl": url, **query}, "if_none_match": tag}


def cached(url: str, tag: str | None = None) -> dict[str, Any]:
    return {"path": CACHE, "query": {"url": url}, "if_none_match": tag}


def notify(url: str, purpose: str | None = "wechat-notification-image", tag: str | None = None) -> dict[str, Any]:
    return {"path": NOTIFY, "query": {"url": url}, "sign": purpose, "if_none_match": tag}


def signed(request: dict[str, Any], purpose: str = "image-proxy") -> dict[str, Any]:
    return {**request, "sign": purpose}


def scenario(name: str, requests: list[dict[str, Any]], remote: dict[str, Any] | None = None, **config: Any) -> dict[str, Any]:
    return {"name": name, "config": {**BASE_CONFIG, **config}, "remote": remote or {}, "requests": requests}


def api_scenarios() -> list[dict[str, Any]]:
    from hashlib import md5  # noqa: PLC0415

    samples = make_samples()
    tag = md5(samples["jpeg"]).hexdigest()  # noqa: S324
    hops = {f"https://image.tmdb.org/{i}": [reply(302, location=f"/{i + 1}")] for i in range(8)}
    emby = "http://emby.lan:8096/emby/Items/1/Images/Primary?tag=t&api_key=k"
    raw = "https://raw.githubusercontent.com/o/r/a.png"
    douban = "https://img1.doubanio.com/a.webp"
    return [
        scenario("成功与条件请求", [img(TMDB), img(TMDB, tag=tag), img(TMDB, tag=f'"{tag}"'), img(TMDB, tag="*"), img(TMDB, tag=f"{tag}, x"),
                                    cached(TMDB), cached(TMDB, tag)], {TMDB: [reply(body="jpeg", content_type="text/html")]}),
        *(scenario(f"内容 {name}", [img(TMDB)], {TMDB: [reply(body=name, content_type="image/jpeg")]})
          for name in ("png", "apng", "gif-animated", "webp", "bmp", "ico-png", "avif", "svg", "svg-xml", "html", "html-gif", "text", "empty")),
        scenario("参数校验", [
            {"path": f"{IMG}/true", "query": {}}, img(""), {"path": CACHE, "query": {}}, cached(""), {"path": NOTIFY, "query": {}}, img(TMDB, "maybe"),
            img(TMDB, "1"), img(TMDB, "off"), img(TMDB, cache="maybe"), img(TMDB, maxWidth="0"), img(TMDB, maxWidth="2049"), img(TMDB, quality="-1"),
            img(TMDB, quality="101"), img(TMDB, maxWidth="x", quality=""), img(TMDB, maxWidth="2048", quality="0"),
        ], {TMDB: [reply(body="jpeg")]}),
        scenario("域名与地址检查", [
            img("https://evil.example/a"), img("https://image.tmdb.org.evil.example/a"), img("https://missing.example/a"), cached("https://internal.example/a"),
            img("https://mixed.example/a"), img("http://127.0.0.1/a"), img("ftp://image.tmdb.org/a"), img("https://["), cached("https://mapped.example/a"),
        ], domains=["missing.example", "internal.example", "mixed.example", "127.0.0.1", "mapped.example"], tmdb="https://image.tmdb.org"),
        scenario("站点域名", [img("https://public.example/a.png"), img("https://cdn.example:8443/a.png"), img("https://cdn.example/a.png")],
                 {PUBLIC: [reply(body="png")], "https://cdn.example:8443/a.png": [reply(body="png")]},
                 sites=[{"domain": "public.example", "url": "https://cdn.example:8443/index.php"}, {"domain": "bad", "url": "https://["}]),
        scenario("代理选择", [img(TMDB, "true"), img(TMDB, "false"), cached(TMDB), cached(douban), img(douban, "true"), cached(emby)],
                 {TMDB: [reply(body="jpeg")], douban: [reply(body="webp")], emby: [reply(body="jpeg")]}, proxy=PROXY,
                 servers=[{"host": "http://emby.lan:8096"}]),
        scenario("非公网网段", [img("https://fake.example/a"), img("https://fakemix.example/a")], {"https://fake.example/a": [reply(body="png")]},
                 domains=["fake.example", "fakemix.example"], ranges=["198.18.0.0/15"]),
        scenario("媒体服务器缩略图", [img(emby), img(emby, maxWidth="400", quality="80"), signed(img(emby, maxWidth="400")),
                                       img("http://emby.lan:9000/a"), img("http://192.168.1.5:8096/Items/1/Images/Primary", quality="50")],
                 {emby: [reply(body="jpeg")], f"{emby}&maxWidth=400&quality=80": [reply(body="png")], f"{emby}&maxWidth=400": [reply(body="gif")],
                  "http://192.168.1.5:8096/Items/1/Images/Primary?quality=50": [reply(body="png")]},
                 servers=[{"host": "http://emby.lan:8096/emby"}, {"play_host": "192.168.1.5:8096"}]),
        scenario("签名地址", [signed(img("https://internal.example/a")), signed(img("https://internal.example/a"), "other"), img("https://internal.example/a#mp_sig=1&mp_purpose=image-proxy"),
                               signed(cached("https://evil.example/b"))],
                 {"https://internal.example/a": [reply(body="png")], "https://evil.example/b": [reply(302, location="https://internal.example/a")]}),
        scenario("磁盘缓存", [img(TMDB), img(TMDB, cache="true"), img(TMDB, cache="true"), img(TMDB), img(f"{TMDB}?x", cache="1"), cached(TMDB)],
                 {TMDB: [reply(body="jpeg"), reply(body="png"), reply(body="gif")], f"{TMDB}?x": [reply(500), reply(500)]}),
        scenario("全局缓存", [cached(TMDB), cached(TMDB), cached(TMDB, tag)], {TMDB: [reply(body="jpeg"), reply(404)]}, global_cache=True),
        scenario("失败与重试", [img(f"{TMDB}?{i}") for i in range(7)], {
            f"{TMDB}?0": [reply(404), reply(body="png")], f"{TMDB}?1": [reply(503), reply(body="png")], f"{TMDB}?2": [None, reply(body="png")],
            f"{TMDB}?3": [reply(408), reply(500), reply(body="png")], f"{TMDB}?4": [None, None, reply(body="png")], f"{TMDB}?5": [reply(206, "png")],
            f"{TMDB}?6": [reply(200, "text"), reply(body="png")]}),
        scenario("重定向", [img("https://image.tmdb.org/3"), img("https://image.tmdb.org/2"), img("https://image.tmdb.org/public"),
                             img("https://image.tmdb.org/internal"), img("https://image.tmdb.org/loop"), img("https://image.tmdb.org/user"),
                             img("https://image.tmdb.org/none"), img("https://image.tmdb.org/retry"), img("https://image.tmdb.org/emby"), img("https://image.tmdb.org/nofollow")],
                 {**hops, "https://image.tmdb.org/8": [reply(body="png")], "https://image.tmdb.org/public": [reply(301, location="https://public.example/a.png#x")],
                  PUBLIC: [reply(body="png")], "https://image.tmdb.org/internal": [reply(302, location="https://internal.example/a")],
                  "https://image.tmdb.org/loop": [reply(307, location="http://127.0.0.1/a")], "https://image.tmdb.org/user": [reply(302, location="https://u@public.example/a.png")],
                  "https://image.tmdb.org/none": [reply(302)], "https://image.tmdb.org/retry": [reply(302, location="/r2"), reply(308, location="/r3")],
                  "https://image.tmdb.org/r2": [reply(502)], "https://image.tmdb.org/r3": [reply(body="png")],
                  "https://image.tmdb.org/emby": [reply(303, location="http://emby.lan:8096/a")], "http://emby.lan:8096/a": [reply(body="png")],
                  "https://image.tmdb.org/nofollow": [reply(300, location="/8")]},
                 servers=[{"host": "emby.lan:8096"}]),
        scenario("重定向的非公网网段", [img("https://image.tmdb.org/listed"), img("https://image.tmdb.org/unlisted")],
                 {"https://image.tmdb.org/listed": [reply(302, location="https://fake.example/a")], "https://fake.example/a": [reply(body="png")],
                  "https://image.tmdb.org/unlisted": [reply(302, location="https://fakemix.example/a")]},
                 domains=["fake.example"], ranges=["198.18.0.0/15", "10.0.0.0/8"]),
        scenario("重定向的 Cookie", [img(f"{douban}?1"), img(f"{douban}?2")],
                 {f"{douban}?1": [reply(302, location="/b", set_cookie=["a=1; Path=/", "b=2; Path=/other", "c=3; Expires=Wed, 01 Jan 2020 00:00:00 GMT"])],
                  "https://img1.doubanio.com/b": [reply(302, location="/c", set_cookie=["d=4"])], "https://img1.doubanio.com/c": [reply(body="webp")],
                  f"{douban}?2": [reply(302, location="/back", set_cookie=["a=1; Path=/"])], "https://img1.doubanio.com/back": [reply(302, location="https://public.example/x")],
                  "https://public.example/x": [reply(302, location="https://img1.doubanio.com/c", set_cookie=["evil=1"])]}, proxy=PROXY),
        scenario("GitHub 镜像", [img(raw, "true"), img(f"{raw}?token=t", "true"), img("https://raw.githubusercontent.com/f.png", "true")],
                 {f"https://mirror.example/{raw}": [reply(302, location="https://cdn.example/m.png")], "https://cdn.example/m.png": [reply(body="png")],
                  f"{raw}?token=t": [reply(body="gif")], "https://mirror.example/https://raw.githubusercontent.com/f.png": [reply(404)],
                  "https://raw.githubusercontent.com/f.png": [reply(body="gif")]}, proxy=PROXY, github_proxy="https://mirror.example/"),
        scenario("GitHub 镜像地址不安全", [img(raw)], {raw: [reply(body="png")]}, github_proxy="https://internal.example"),
        scenario("通知图片", [notify(douban), notify(douban, tag=md5(samples["webp"]).hexdigest()), notify(douban, None), notify(douban, "image-proxy"),  # noqa: S324
                               notify("https://image.tmdb.org/a"), notify("https://img1.doubanio.com/missing"), notify(""), notify("https://doubanio.com@evil.example/a")],
                 {douban: [reply(body="webp")]}),
    ]


# ---------------------------------------------------------------------------
# 子进程
# ---------------------------------------------------------------------------
def _patch(python_repo: str) -> Any:
    """装好运行时配置，并把解析换成固定结果；返回可逐场景改写的配置。"""
    from types import SimpleNamespace  # noqa: PLC0415

    settings = access_contract._setup(python_repo)  # noqa: SLF001
    import app.application.image as image  # noqa: PLC0415
    from app.adapters.network import ip  # noqa: PLC0415
    from app.api.endpoints import system  # noqa: PLC0415
    from app.application.messaging import image as messaging  # noqa: PLC0415
    from app.application.security import url as security  # noqa: PLC0415
    from app.application.security.image import SiteImageDomainCache  # noqa: PLC0415

    class Resolver:
        def resolve(self, hostname: str) -> Any:
            return DNS.get(hostname)

        async def async_resolve(self, hostname: str) -> Any:
            return DNS.get(hostname)

    def by_name(host: str) -> str:
        found = [a for a in DNS.get(host, []) if ":" not in a]
        if not found:
            raise OSError(host)
        return found[0]

    state = SimpleNamespace(values={}, sites=[], servers=[], chain=None)
    security.configure_dns_resolver(Resolver())
    security.get_token_runtime_config = lambda: SimpleNamespace(resource_secret_key=SECRET)
    ip.socket = SimpleNamespace(**{**vars(ip.socket), "gethostbyname": by_name})
    image.get_chain_runtime_config_snapshot = lambda: state.chain
    messaging.get_runtime_setting = lambda key: state.values.get(key)
    system.get_runtime_settings = lambda: SimpleNamespace(get=lambda key, default=None: state.values.get(key, default))
    system.get_mediaserver_configs = lambda: [SimpleNamespace(config=c) for c in state.servers]

    class Sites:
        async def list(self, *_args: Any, **_kwargs: Any) -> Any:
            return [SimpleNamespace(**site) for site in state.sites]

    system.get_configured_site_query_service = Sites
    state.reset_sites = lambda: setattr(system, "site_image_domains", SiteImageDomainCache())
    state.settings, state.image, state.system, state.messaging, state.security = settings, image, system, messaging, security
    return state


def child_units(payload_: dict[str, Any]) -> dict[str, Any]:
    import asyncio  # noqa: PLC0415
    import ipaddress  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    state = _patch(payload_["python_repo"])
    utils, helper = state.security.SecurityUtils, state.image.ImageHelper
    from app.application.security.image import normalize_image_domain  # noqa: PLC0415
    from app.foundation.url import url_matches_trusted_hosts  # noqa: PLC0415

    state.chain = SimpleNamespace(github_proxy="", image_proxy_allowed_private_ranges=())

    def quiet(function: Any, *args: Any) -> Any:
        try:
            return function(*args)
        except ValueError:
            return {"error": "ValueError"}

    def network(value: str) -> Any:
        found = utils._parse_ip_networks([value])  # noqa: SLF001
        return [a for a in ADDRESSES if ipaddress.ip_address(a) in found[0]] if found else None

    def verify(old: str, new: str) -> dict[str, Any]:
        url = utils.sign_url("https://a.example/x.jpg").replace(old, new, 1)
        try:
            return {"url": url, "result": utils.verify_signed_url(url)}
        except TypeError:
            return {"url": url, "result": {"error": "TypeError"}}

    def mirror(prefix: str, url: str) -> Any:
        state.chain.github_proxy = prefix
        request = helper._github_mirror_request(helper._fetch_request(url, None, False, None), None)  # noqa: SLF001
        return request and request.url

    def wechat(url: str, domain: str, prefix: str) -> Any:
        state.values = {"APP_DOMAIN": domain, "API_V1_STR": prefix}
        return state.messaging.build_wechat_image_url(url)

    def servers(configs: list[Any]) -> list[str]:
        state.servers = configs
        return sorted(state.system._get_image_proxy_trusted_hosts())  # noqa: SLF001

    async def decide(case: dict[str, Any]) -> dict[str, Any]:
        url = utils.sign_url(case["url"]) if case["sign"] else case["url"]
        options = {"allowed_private_ranges": case["ranges"], "trusted_hosts": case["trusted"]}
        diagnosis = await utils.evaluate_url_safety_async(url, case["allowed"], block_private=True, allowed_private_ranges=case["ranges"])
        return {**case, "url": url, "reason": diagnosis.reason.value, "first": await utils.is_safe_image_url_async(url, case["allowed"], **options),
                "redirect": await utils.is_safe_image_redirect_url_async(url, case["allowed"], **options)}

    async def decide_all() -> list[Any]:
        return [await decide(case) for case in DECISIONS]

    signed_urls = [utils.sign_url(DOUBAN, purpose) for purpose in ("wechat-notification-image", "image-proxy")]
    return {
        "secret": SECRET, "dns": DNS,
        "addresses": [{"ip": a, "global": ipaddress.ip_address(a).is_global, "private": ipaddress.ip_address(a).is_private} for a in ADDRESSES],
        "networks": [{"network": n, "contains": network(n)} for n in NETWORKS],
        "allowlist": [{"url": u, "allowed": HOSTS, "host": utils._check_url_allowlist(u, HOSTS, False)} for u in URLS],  # noqa: SLF001
        "trusted": [{"url": u, "hosts": h, "result": url_matches_trusted_hosts(u, h)} for u in URLS for h in TRUSTED],
        "site_domains": [{"address": a, "result": normalize_image_domain(a)} for a in SITE_ADDRESSES],
        "server_hosts": [{"configs": c, "result": servers(c)} for c in SERVER_HOSTS],
        "sign": [{"url": u, "purpose": p, "result": utils.sign_url(u, p), "stripped": utils.strip_url_signature(u)}
                 for u in SIGN_URLS for p in ("image-proxy", "wechat-notification-image")],
        "verify": [verify(*case) for case in SIG_CASES],
        "thumbnail": [{"url": u, "max_width": w, "quality": q, "result": helper.thumbnail_url(u, w, q)} for u, w, q in THUMBNAILS],
        "mirror": [{"prefix": p, "url": u, "result": mirror(p, u)} for p, u in MIRRORS],
        "redirect": [{"url": u, "location": loc, "result": helper._redirect_target(SimpleNamespace(headers={"location": loc}), u)}  # noqa: SLF001
                     for u, loc in REDIRECTS],
        "wechat": [{"url": u, "app_domain": d, "api_prefix": p, "result": wechat(u, d, p)} for u, d, p in WECHAT],
        "wechat_verify": [{"url": u, "result": state.messaging.verify_wechat_image_url(u)}
                          for u in (*signed_urls, DOUBAN, "", utils.sign_url("https://image.tmdb.org/a", "wechat-notification-image"),
                                    utils.sign_url("https://doubanio.com./a", "wechat-notification-image"),
                                    utils.sign_url("https://doubanio.com@evil.example/a", "wechat-notification-image"))],
        "decisions": asyncio.run(decide_all()),
    }


def child_formats(payload_: dict[str, Any]) -> dict[str, Any]:
    import warnings  # noqa: PLC0415

    state = _patch(payload_["python_repo"])
    warnings.simplefilter("ignore")
    mime = state.image.ImageHelper.get_image_mime_type
    samples = make_samples()
    samples |= {"png-max": bomb(13377, 13378), "png-bomb": bomb(13378, 13378), "png-zero": bomb(0, 5)}

    def result(content: bytes) -> list[str | None]:
        return [mime(content, verify=True), mime(content, verify=False)]

    return {"samples": [{
        "name": name, "content": base64.b64encode(content).decode(), "result": result(content),
        "variants": [{**change, "result": result(mutate(content, change))} for change in (variants(content) if name in MUTATED else [])],
    } for name, content in samples.items()]}


def child_api(payload_: dict[str, Any]) -> dict[str, Any]:
    import shutil  # noqa: PLC0415
    from hashlib import md5  # noqa: PLC0415
    from types import SimpleNamespace  # noqa: PLC0415

    state = _patch(payload_["python_repo"])
    from fastapi import FastAPI, HTTPException  # noqa: PLC0415
    from fastapi.exceptions import RequestValidationError  # noqa: PLC0415
    from fastapi.testclient import TestClient  # noqa: PLC0415

    from app import factory  # noqa: PLC0415
    from app.adapters.network.ip import IpUtils  # noqa: PLC0415
    from app.adapters.web.security.access import verify_resource_token  # noqa: PLC0415
    from app.runtime.config import settings  # noqa: PLC0415

    samples = make_samples()
    names = {md5(content).hexdigest(): name for name, content in samples.items()}  # noqa: S324
    outbound: list[dict[str, Any]] = []
    remote: dict[str, list[Any]] = {}

    class Transport:
        async def async_get(self, url: str, *, options: Any) -> Any:
            url = url.partition("#")[0]  # 片段不会发出
            outbound.append({"url": url, "proxy": options["proxies"], "referer": options["referer"], "timeout": options.get("timeout"),
                             "cookie": options.get("cookie_header") or options.get("cookies")})
            queue = remote.get(url) or [reply(404)]
            response = queue.pop(0) if len(queue) > 1 else queue[0]
            if response is None:
                return None
            headers = {}
            for name, value in response["headers"]:
                headers[name] = value
            return SimpleNamespace(status_code=response["status"], content=samples.get(response["body"] or "", b""), headers=headers,
                                   set_cookie_headers=tuple(v for k, v in response["headers"] if k == "set-cookie"))

    state.image.configure_image_ports(transport=Transport(), internal_address=IpUtils)
    app = FastAPI()
    app.add_exception_handler(HTTPException, factory.localized_http_exception_handler)
    app.add_exception_handler(RequestValidationError, factory.localized_validation_exception_handler)
    app.add_exception_handler(Exception, factory.localized_unhandled_exception_handler)
    app.include_router(state.system.router, prefix="/api/v1/system")
    app.dependency_overrides[verify_resource_token] = lambda: None
    client = TestClient(app, raise_server_exceptions=False)
    client.headers.clear()
    cache_dir = Path(settings.CACHE_PATH)
    scenarios = []
    for case in api_scenarios():
        config = case["config"]
        shutil.rmtree(cache_dir / "images", ignore_errors=True)
        state.sites, state.servers = config["sites"], config["servers"]
        state.reset_sites()
        state.values = {"SECURITY_IMAGE_DOMAINS": config["domains"], "TMDB_IMAGE_DOMAIN": config["tmdb"], "IMAGE_PROXY_ALLOWED_PRIVATE_RANGES": config["ranges"],
                        "GLOBAL_IMAGE_CACHE": config["global_cache"]}
        state.chain = SimpleNamespace(cache_path=cache_dir, github_proxy=config["github_proxy"], image_proxy_allowed_private_ranges=tuple(config["ranges"]),
                                      proxy=config["proxy"], normal_user_agent="synthetic-agent")
        state.image.ImageHelper._instances = {}  # noqa: SLF001
        remote.clear()
        remote.update({url: list(replies) for url, replies in case["remote"].items()})
        replies = []
        for request in case["requests"]:
            outbound.clear()
            query = dict(request["query"])
            if request.get("sign"):
                key = "imgurl" if "imgurl" in query else "url"
                query[key] = state.security.SecurityUtils.sign_url(query[key], request["sign"])
            headers = {"if-none-match": request["if_none_match"]} if request.get("if_none_match") else {}
            response = client.get(request["path"], params=query, headers=headers)
            digest = md5(response.content).hexdigest()  # noqa: S324
            images = cache_dir / "images"
            replies.append({
                "request": {"path": request["path"], "query": query, "if_none_match": request.get("if_none_match")},
                "status": response.status_code, "headers": dict(sorted(response.headers.items())),
                "body": {"sample": names[digest]} if response.content and digest in names else {"text": response.text},
                "outbound": list(outbound),
                "cached": sorted(names[md5(p.read_bytes()).hexdigest()] for p in images.iterdir()) if images.is_dir() else [],  # noqa: S324
            })
        scenarios.append({k: v for k, v in case.items() if k != "requests"} | {"replies": replies})
    return {"secret": SECRET, "dns": DNS, "samples": {n: base64.b64encode(c).decode() for n, c in samples.items()}, "scenarios": scenarios}


CHILDREN = {"units": child_units, "formats": child_formats, "api": child_api}


# ---------------------------------------------------------------------------
# 主进程
# ---------------------------------------------------------------------------
def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    parser.add_argument("--python-repo", required=True)
    parser.add_argument("--output-dir")
    parser.add_argument("--child", choices=sorted(CHILDREN))
    args = parser.parse_args()
    python_repo = os.path.abspath(args.python_repo)
    if args.child:
        payload_ = json.loads(sys.stdin.read() or "{}")
        payload_.setdefault("python_repo", python_repo)
        result = CHILDREN[args.child](payload_)
        sys.stdout = sys.__stdout__
        print(json.dumps(result, ensure_ascii=True))
        return 0
    if not args.output_dir:
        parser.error("需要 --output-dir")
    output = Path(args.output_dir)
    output.mkdir(parents=True, exist_ok=True)
    transfer.__file__ = os.path.abspath(__file__)  # 子进程运行本脚本
    counts = {
        "units": lambda d: sum(len(v) for k, v in d.items() if k not in ("secret", "dns")),
        "formats": lambda d: sum(1 + len(s["variants"]) for s in d["samples"]),
        "api": lambda d: sum(len(s["replies"]) for s in d["scenarios"]),
    }
    for name, count in counts.items():
        data = transfer._run_child(name, python_repo)  # noqa: SLF001
        meta = transfer._meta(python_repo, {"generator": GENERATOR, "items": count(data)})  # noqa: SLF001
        # 图片变体很多，每个样本占一行。
        if name == "formats":
            rows = ",\n".join(f"  {json.dumps(s, ensure_ascii=False, separators=(',', ':'))}" for s in data["samples"])
            text = f'{{"meta": {json.dumps(meta, ensure_ascii=False)}, "samples": [\n{rows}\n]}}\n'
        else:
            text = json.dumps({"meta": meta, **data}, ensure_ascii=False, indent=1) + "\n"
        (output / f"{name}.json").write_text(text, encoding="utf-8")
        print(f"{name}：{count(data)} 项")
    return 0


if __name__ == "__main__":
    sys.exit(main())
