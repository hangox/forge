#!/usr/bin/env python3
"""对 `debug_session_vectors.json` 里的密文做**独立实现交叉验证**。

# 为什么需要它

`debug_session_vectors.json` 里的值是**本仓库自己的 Rust 实现**生成的。拿它去断言
"实现与向量一致"，只是在说"实现没变"，**不构成任何正确性证据**——如果实现从一开始就把
nonce 的字节序写反了，向量会忠实地把这个错误也冻进来，测试照样全绿。

这个脚本用 **pycryptodome**（另一套 ChaCha20-Poly1305 实现，与 Rust 侧的
`chacha20poly1305` crate 没有任何共享代码）按同样的布局重算一遍，逐字节比对。

# 它验证了什么、没验证什么

✅ **验证**：nonce 布局（4 字节零 ‖ 8 字节大端计数器）、AAD 的构造（`sid ‖ connId`）、
   密文与 tag 的拼接顺序。
❌ **没验证**：BLAKE3 的派生结果。`derive_key` 的产物是本脚本的**输入**，本机没有第二个
   BLAKE3 实现（`b3sum` 未安装）可以对照。派生那几组目前只是"冻结"，不是"被外部确认过"。

# 怎么跑

    pip install pycryptodome        # 或用任何提供 Crypto.Cipher.ChaCha20_Poly1305 的包
    python3 crates/forge-client/tests/data/cross_check_chacha.py

退出码 0 = 全部一致；1 = 有不一致（或探针失效）。
"""
import json
import pathlib
import sys

VECTORS = pathlib.Path(__file__).resolve().parent / "debug_session_vectors.json"


def fail(msg: str) -> None:
    print(f"🔴 {msg}")
    sys.exit(1)


def main() -> int:
    try:
        from Crypto.Cipher import ChaCha20_Poly1305
    except ImportError:
        # 缺依赖不等于"验证通过"——退出码必须是失败，绝不能静默返回 0
        fail("pycryptodome 未安装（pip install pycryptodome）；本次不产生任何结论")

    v = json.loads(VECTORS.read_text())
    d = v["derivations"][0]

    # 这条链是：JSON.host_to_joiner（Rust 的 BLAKE3 派生）→ pycryptodome 加密 → 比对密文。
    key = bytes.fromhex(d["host_to_joiner"])
    sid = v["pair_code"]["sid"].encode()
    conn = bytes.fromhex(d["conn_id"])
    aad = sid + conn
    print(f"key   = {key.hex()}")
    print(f"aad   = {aad.hex()}  (sid={sid.decode()!r} ‖ connId)")
    print("nonce = 4 字节零 ‖ 8 字节大端计数器\n")

    ok = True
    for item in v["sealed"]:
        counter = item["counter"]
        pt = bytes.fromhex(item["plaintext_hex"])
        expected = item["ciphertext_hex"]
        nonce = b"\x00" * 4 + counter.to_bytes(8, "big")
        cipher = ChaCha20_Poly1305.new(key=key, nonce=nonce)
        cipher.update(aad)
        ct, tag = cipher.encrypt_and_digest(pt)
        got = (ct + tag).hex()
        same = got == expected
        ok &= same
        print(f"counter={counter}  nonce={nonce.hex()}")
        print(f"  rust   = {expected}")
        print(f"  python = {got}   {'✅' if same else '🔴 不一致'}")

    # ── 探针自检：一致必须是"因为对"而不是"因为什么都一致" ──
    # §㊺/§91：一个探针如果坏掉了仍然给出好看的输出，它永远不会告诉你它坏了。
    # 这两条反证把"探针有判别力"当场证明出来。
    #
    # 🔴 **必须挑 counter != 0 的那一项**：(0).to_bytes(8,'big') == (0).to_bytes(8,'little')
    # ——counter=0 时大小端表示完全相同，拿它做的"小端反证"根本区分不出两种布局，
    # 于是那条反证会报出"两者相同"并**误判成探针失效**（本脚本第一版就是这么栽的）。
    # 下面是显式的前提断言，让这个坑将来再被踩到时当场说清楚原因。
    item = next((i for i in v["sealed"] if i["counter"] != 0), None)
    if item is None:
        fail("向量里没有 counter != 0 的样本，无法做 nonce 字节序的反证；本次不产生任何结论")
    counter = item["counter"]
    if counter.to_bytes(8, "big") == counter.to_bytes(8, "little"):
        fail(f"前提不成立：counter={counter} 的大小端表示相同，这条反证没有判别力")
    pt = bytes.fromhex(item["plaintext_hex"])
    expected_ct = item["ciphertext_hex"]

    # 反证 ①：nonce 用小端 ⇒ 密文必须不同
    bad_nonce = b"\x00" * 4 + counter.to_bytes(8, "little")
    c = ChaCha20_Poly1305.new(key=key, nonce=bad_nonce)
    c.update(aad)
    if c.encrypt_and_digest(pt)[0].hex() == expected_ct[: len(pt) * 2]:
        fail("反证失败：小端 nonce 与标准 nonce 给出相同密文，探针没有判别力")
    print(f"\n反证 ①（counter={counter} 用小端 nonce）：密文不同 ✅")

    # 反证 ②：AAD 置空 ⇒ 密文部分相同、**只有 tag 不同**。
    # 这条同时说明了一件事：AAD 出错时密文本身看不出来，只有 tag 会变——
    # 所以"AAD 有没有生效"这件事必须由专门的断言盯着（见 crypto.rs 的 `aad_绑定到具体连接`）。
    c = ChaCha20_Poly1305.new(key=key, nonce=b"\x00" * 4 + counter.to_bytes(8, "big"))
    c.update(b"")
    ct2, tag2 = c.encrypt_and_digest(pt)
    if ct2.hex() != expected_ct[: len(pt) * 2] or tag2.hex() == expected_ct[len(pt) * 2 :]:
        fail("反证失败：空 AAD 的结果与预期不符（本应只改 tag），探针可能测错了对象")
    print("反证 ②（空 AAD）：密文相同、只有 tag 不同 ✅")

    if not ok:
        fail("有密文与独立实现不一致")
    print("\n✅ 交叉验证通过：nonce 布局 / AAD / 密文布局与独立实现逐字节一致")
    print("⚠️  BLAKE3 派生未经独立验证（本机没有第二个 BLAKE3 实现），那几组只是冻结。")
    return 0


if __name__ == "__main__":
    sys.exit(main())
