"""对拍工具的公共部分：载入原项目（只读），固定随机种子，写出夹具。

用法：HUICE_DIR=/path/to/huice python3 tools/parity/gen_rules.py
原项目目录只读取、不修改（关掉字节码缓存）。私钥都是公开的测试值。
"""
import gzip
import json
import os
import pathlib
import random
import sys

sys.dont_write_bytecode = True
HUICE = pathlib.Path(os.environ.get("HUICE_DIR", "/home/user/7ccccc21x/huice"))
if not (HUICE / "preopen.py").exists():
    sys.exit(f"找不到原项目：{HUICE}（用 HUICE_DIR 指定）")
sys.path.insert(0, str(HUICE))
os.environ.setdefault("STATE_DB", ":memory:")

OUT = pathlib.Path(__file__).resolve().parents[2] / "tests" / "fixtures"
RNG = random.Random(20261223)


def write(name, data):
    OUT.mkdir(parents=True, exist_ok=True)
    path = OUT / name
    text = json.dumps(data, ensure_ascii=False, separators=(",", ":")) + "\n"
    if name.endswith(".gz"):
        path.write_bytes(gzip.compress(text.encode(), 9, mtime=0))
    else:
        path.write_text(text, encoding="utf-8")
    print(f"{path.name}: {path.stat().st_size / 1024:.0f} KB")
