#!/bin/bash
# Finder/Terminal launcher; keep next to diagnose_opencode_macos.py.
cd -- "$(dirname -- "$0")" || exit 2

if ! command -v python3 >/dev/null 2>&1 || ! python3 -c 'import sys; sys.exit(sys.version_info < (3, 9))'; then
  echo "需要 Python 3.9 或更新版本。此脚本不会自动安装软件。"
  result=2
else
  python3 ./diagnose_opencode_macos.py --rounds 3 --wait-seconds 120
  result=$?
fi

echo
if [ -t 0 ]; then
  read -r -p "排查已结束，按回车关闭窗口。" codepet_diagnostic_reply
fi
exit "$result"
