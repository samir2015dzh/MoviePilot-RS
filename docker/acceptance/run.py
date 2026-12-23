#!/usr/bin/env python3
"""对真实镜像做验收。说明与结果见 docs/p9-acceptance.md。

    python3 docker/acceptance/run.py <镜像> [场景 …] [--keep] [--trace]

不写场景时跑 `short`（几分钟，CI 用）。`--keep` 结束后保留环境供查看，用 `docker rm`、`docker network rm` 自行删除。
"""

import os
import sys

sys.dont_write_bytecode = True

import browser  # noqa: E402
import crash  # noqa: E402
import flow  # noqa: E402
import lifecycle  # noqa: E402
import plugins  # noqa: E402
import subscription  # noqa: E402
from stack import Report, Stack, main_guard  # noqa: E402


def short(stack, report):
    flow.main_flow(stack, report)
    flow.existing(stack, report)
    flow.secrets(stack, report)


SCENARIOS = {"short": short, "subscription": subscription.run, "plugins": plugins.run, "crash": crash.run, "lifecycle": lifecycle.run, "browser": browser.run}


def main():
    names = [part for part in sys.argv[1:] if not part.startswith("--")]
    if not names or set(names[1:]) - set(SCENARIOS):
        print(__doc__, "场景：", " ".join(SCENARIOS))
        return 2
    stack = Stack(names[0], subnet=os.environ.get("ACCEPTANCE_SUBNET", "11.110.0.0/24"), keep="--keep" in sys.argv)
    report = Report()

    def work():
        stack.prepare()
        report.note(f"从启动到就绪 {stack.create()} 秒")
        (browser if "browser" in names[1:] else flow).initialize(stack, report)
        flow.configure(stack, report)
        for name in names[1:] or ["short"]:
            if name == "plugins" and "browser" in names:
                plugins.run(stack, report, browser)
            else:
                SCENARIOS[name](stack, report)

    return main_guard(stack, report, work)


if __name__ == "__main__":
    sys.exit(main())
