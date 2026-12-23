"""
构建镜像时下载外部文件：只允许 https，支持 SHA256 校验，失败时重试。只用标准库，基础镜像里不必另装 curl。

    fetch.py <网址> <保存位置> [SHA256]
"""

import hashlib
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

ATTEMPTS = 4


def download(url: str, expected: str) -> bytes:
    """
    下载并核对校验值；4xx 不重试。
    """
    if not url.startswith("https://"):
        raise SystemExit(f"只允许 https：{url}")
    for attempt in range(1, ATTEMPTS + 1):
        try:
            with urllib.request.urlopen(url, timeout=60) as response:
                data = response.read()
            break
        except urllib.error.HTTPError as error:
            if error.code < 500 or attempt == ATTEMPTS:
                raise SystemExit(f"下载失败（HTTP {error.code}）：{url}") from error
        except OSError as error:
            if attempt == ATTEMPTS:
                raise SystemExit(f"下载失败（{error}）：{url}") from error
        time.sleep(2 * attempt)
    if not data:
        raise SystemExit(f"下载到空文件：{url}")
    actual = hashlib.sha256(data).hexdigest()
    if expected and actual != expected.lower():
        raise SystemExit(f"校验值不符：应为 {expected}，实为 {actual}：{url}")
    print(f"{actual}  {url}" + ("" if expected else "（没有给出校验值，未核对）"))
    return data


def main(arguments: list[str]) -> None:
    """
    按参数下载到指定位置。
    """
    url, target, *rest = arguments
    data = download(url, rest[0] if rest else "")
    Path(target).parent.mkdir(parents=True, exist_ok=True)
    Path(target).write_bytes(data)


if __name__ == "__main__":
    main(sys.argv[1:])
