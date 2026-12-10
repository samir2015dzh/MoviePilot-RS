#!/usr/bin/env python3
"""
从 Python 版导出简繁转换契约（工单 #34 后续：接入 zhconv）。

Python 侧的 ``app.foundation.text.convert(text, "zh-hans")`` 经 ``moviepilot_rust.zhconv_fast``
调用 Rust crate ``zhconv``（MediaWiki 规则集）。本脚本在隔离子进程中对一组固定样例调用该入口，
记录原文与转换结果，供 ``mp-media`` 的 ``ZhconvConverter`` 逐条对拍。只读 Python 仓，不连网络。

    /path/to/venv/bin/python scripts/export_zhconv_contract.py \
        --python-repo /path/to/MoviePilot --output-dir contracts/zhconv
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from pathlib import Path
from typing import Any

GENERATOR = "scripts/export_zhconv_contract.py"
TARGET = "zh-hans"

# 样例：繁体/简体/混排片名、港台用词差异、日文汉字、MediaWiki 转换语法、标点与空白、空串。
SAMPLES: list[str] = [
    "",
    " ",
    "The Matrix",
    "駭客任務",
    "黑客帝国",
    "神鬼奇航：鬼盜船魔咒",
    "加勒比海盜",
    "魔戒首部曲：魔戒現身",
    "哈利波特：神秘的魔法石",
    "冰與火之歌：權力遊戲",
    "權力的遊戲",
    "絕命毒師",
    "後宮甄嬛傳",
    "後天",
    "皇后",
    "乾隆王朝",
    "乾杯",
    "乾燥",
    "頭髮",
    "發現",
    "復仇者聯盟",
    "重複",
    "回覆",
    "鍾無艷",
    "鐘錶",
    "台灣",
    "臺灣",
    "香港電影",
    "電視劇",
    "動畫",
    "電影",
    "紀錄片",
    "綜藝節目",
    "軟體",
    "軟件",
    "滑鼠",
    "鼠標",
    "記憶體",
    "伺服器",
    "網際網路",
    "資訊",
    "計程車",
    "馬鈴薯",
    "雪梨",
    "紐西蘭",
    "義大利",
    "寮國",
    "瞭解",
    "了解",
    "著名",
    "看著",
    "著作",
    "裡面",
    "裏面",
    "麵包",
    "面條",
    "製作",
    "制度",
    "於是",
    "姓於",
    "千與千尋",
    "神隱少女",
    "龍貓",
    "名偵探柯南",
    "進擊的巨人",
    "鬼滅之刃",
    "咒術迴戰",
    "間諜家家酒",
    "葬送的芙莉蓮",
    "鋼之鍊金術師",
    "新世紀福音戰士",
    "攻殼機動隊",
    "灌籃高手",
    "航海王",
    "海賊王",
    "火影忍者",
    "七龍珠",
    "藍色監獄",
    "我的英雄學院",
    "排球少年！！",
    "孤獨搖滾！",
    "輝夜姬想讓人告白～天才們的戀愛頭腦戰～",
    "ぼっち・ざ・ろっく！",
    "鬼滅の刃",
    "進撃の巨人",
    "東京喰種",
    "銀魂",
    "請回答1988",
    "機智醫生生活",
    "魷魚遊戲",
    "黑暗榮耀",
    "愛的迫降",
    "陳情令",
    "琅琊榜",
    "慶餘年",
    "長安十二時辰",
    "甄嬛傳",
    "延禧攻略",
    "三體",
    "流浪地球",
    "無間道",
    "臥虎藏龍",
    "英雄本色",
    "霸王別姬",
    "花樣年華",
    "重慶森林",
    "阿凡達：水之道",
    "星際效應",
    "全面啟動",
    "蝙蝠俠：黑暗騎士",
    "鐵達尼號",
    "侏羅紀公園",
    "玩具總動員",
    "腦筋急轉彎",
    "冰雪奇緣",
    "復仇者聯盟：終局之戰",
    "蜘蛛人：無家日",
    "Spider-Man: 無家日 (2021)",
    "S01E01 第1集",
    "第一季 第02話",
    "4K 藍光 原盤",
    "簡繁英雙語字幕",
    "繁體中文",
    "简体中文",
    "-{H|魷魚遊戲=>zh-hans:鱿鱼游戏;}-魷魚遊戲",
    "-{測試}-文字",
    "-{zh-hans:简体;zh-hant:繁體;}-",
    "全形　空白",
    "標點，符號。「引號」『雙引號』",
    "𠮷野家",
    "😀 表情 符號",
    "Ünïcödé 混排 測試",
]


def _git_provenance(repo: Path) -> dict[str, Any]:
    sha = subprocess.check_output(["git", "-C", str(repo), "rev-parse", "HEAD"], text=True).strip()
    dirty = bool(
        subprocess.check_output(["git", "-C", str(repo), "status", "--porcelain"], text=True).strip()
    )
    return {"sha": sha, "dirty": dirty}


def _export_in_isolated_worker(python_repo: Path) -> dict[str, Any]:
    worker_code = r'''
import json
import platform
import sys
from importlib import metadata

python_repo = sys.argv[1]
target = sys.argv[2]
sys.path.insert(0, python_repo)

from app.foundation.text import convert

samples = json.loads(sys.stdin.read())
cases = [{"text": text, "result": convert(text, target)} for text in samples]
print(json.dumps({
    "python_version": platform.python_version(),
    "moviepilot_rust": metadata.version("moviepilot_rust"),
    "cases": cases,
}, ensure_ascii=False))
'''
    completed = subprocess.run(
        [sys.executable, "-I", "-B", "-X", "utf8", "-c", worker_code, str(python_repo), TARGET],
        input=json.dumps(SAMPLES, ensure_ascii=False),
        capture_output=True,
        text=True,
        encoding="utf-8",
        cwd=python_repo,
        check=True,
    )
    return json.loads(completed.stdout.strip().splitlines()[-1])


def main() -> int:
    parser = argparse.ArgumentParser(description="导出简繁转换契约")
    parser.add_argument("--python-repo", required=True, type=Path, help="只读 Python 仓路径")
    parser.add_argument("--output-dir", required=True, type=Path, help="输出目录（如 contracts/zhconv）")
    args = parser.parse_args()

    python_repo = args.python_repo.resolve()
    output_dir = args.output_dir.resolve()
    output_dir.mkdir(parents=True, exist_ok=True)

    exported = _export_in_isolated_worker(python_repo)
    document = {
        "meta": {
            "corpus": "zhconv",
            "generator": GENERATOR,
            "schema_version": 1,
            "git": _git_provenance(python_repo),
            "python": exported["python_version"],
            "packages": {"moviepilot_rust": exported["moviepilot_rust"]},
            "entry": "app.foundation.text.convert(text, target)",
            "target": TARGET,
            "count": len(exported["cases"]),
        },
        "cases": exported["cases"],
    }
    target = output_dir / "cases.json"
    target.write_text(
        json.dumps(document, ensure_ascii=False, indent=1, sort_keys=True) + "\n",
        encoding="utf-8",
    )
    print(f"已导出 {target}：{document['meta']['count']} 条")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
