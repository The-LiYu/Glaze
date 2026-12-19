#!/usr/bin/env bash
# 把发布包同步到 Gitee Release：复用已有 Release、跳过已上传附件、失败重试。
# 用法：GITEE_TOKEN=... TAG=v1.0.2 bash scripts/sync-gitee-release.sh dist release-notes.md
set -euo pipefail

: "${GITEE_TOKEN:?missing GITEE_TOKEN}"
: "${TAG:?missing TAG}"

REPO="${GITEE_REPO:-The_Liyu/glaze}"
DIST="${1:-dist}"
NOTES="${2:-}"
API="https://gitee.com/api/v5/repos/${REPO}"

# 已有 Release 直接复用，避免重跑时同名附件重复或删除后重新上传
resp=$(curl -fsS "${API}/releases/tags/${TAG}?access_token=${GITEE_TOKEN}" 2>/dev/null || true)
rid=$(printf '%s' "$resp" | jq -r '.id // empty' 2>/dev/null || true)
if [ -z "$rid" ]; then
  if [ -z "$NOTES" ] || [ ! -s "$NOTES" ]; then
    echo "CHANGELOG.md 缺少 ${TAG} 的更新日志，也没有现成的 Release：${NOTES}" >&2
    exit 1
  fi
  rid=$(curl -fsS -X POST "${API}/releases" \
    -d "access_token=${GITEE_TOKEN}" \
    -d "tag_name=${TAG}" \
    -d "name=${TAG}" \
    -d "target_commitish=main" \
    --data-urlencode "body@${NOTES}" | jq -r '.id')
else
  # 已有 Release 时同步更新正文，避免重跑同步后说明还是旧版
  if [ -n "$NOTES" ] && [ -s "$NOTES" ]; then
    curl -fsS -X PATCH "${API}/releases/${rid}" \
      -d "access_token=${GITEE_TOKEN}" \
      -d "tag_name=${TAG}" \
      -d "name=${TAG}" \
      --data-urlencode "body@${NOTES}" >/dev/null
    echo "Gitee release notes updated"
  fi
fi
echo "Gitee release id: ${rid}"

existing=$(curl -fsS "${API}/releases/${rid}/attach_files?access_token=${GITEE_TOKEN}&per_page=100" \
  | jq -r '.[].name' 2>/dev/null || true)

shopt -s nullglob
files=("$DIST"/Glaze-*)
if [ ${#files[@]} -eq 0 ]; then
  echo "没有可上传的发布文件：${DIST}" >&2
  exit 1
fi

for f in "${files[@]}"; do
  [ -f "$f" ] || continue
  name=$(basename "$f")
  if printf '%s\n' "$existing" | grep -Fxq "$name"; then
    echo "skip existing: ${name}"
    continue
  fi
  ok=0
  for attempt in 1 2 3 4 5 6; do
    echo "upload ${name} (attempt ${attempt})"
    if curl -fsS --connect-timeout 30 --max-time 1200 -X POST \
      "${API}/releases/${rid}/attach_files?access_token=${GITEE_TOKEN}" \
      -F "file=@${f}" >/dev/null; then
      ok=1
      break
    fi
    echo "upload failed, retrying: ${name}" >&2
    sleep 10
  done
  if [ "$ok" != 1 ]; then
    echo "upload failed after retries: ${name}" >&2
    exit 1
  fi
done
