#!/usr/bin/env bash
#
# tests/e2e/mount/cas_delete_test.sh
#
# Issue #724 — the conditional (compare-and-swap) delete, end to
# end against a real S3 backend.
#
# The mount must not delete an object generation the caller never
# observed. This test:
#
#   1. uploads an object out-of-band (`aws s3 cp`)
#   2. reads it through the mount, so the mount observes that
#      generation (and records its ETag)
#   3. replaces the object out-of-band — a different ETag
#   4. `rm`s it through the mount: the delete must be REFUSED and
#      the new generation must survive in the bucket
#   5. `rm`s it again: the retry must delete the current version
#
# The backend is inspected with `aws s3api head-object` (ETag) and
# `aws s3api list-objects-v2` (existence) — not through the FUSE
# view, which the mount's own state could mask.
#
# Prereqs (host side, set in CI):
#   - a mounted mntrs FUSE mount on an S3 bucket
#   - MinIO / SILO running on localhost:9000
#   - aws CLI installed (setup-minio-bucket.sh installs it)
#
# Usage:
#   ./tests/e2e/mount/cas_delete_test.sh [MOUNTPOINT] [BUCKET] [ENDPOINT]
#
# Defaults: /mnt/mntrs-test, test-bucket, http://localhost:9000

set -u

MP="${1:-/mnt/mntrs-test}"
BUCKET="${2:-test-bucket}"
ENDPOINT="${3:-http://localhost:9000}"
AK="${MINIO_ACCESS_KEY:-minioadmin}"
SK="${MINIO_SECRET_KEY:-minioadmin}"
KEY="_ci_cas_delete.txt"

export AWS_ACCESS_KEY_ID="$AK"
export AWS_SECRET_ACCESS_KEY="$SK"
export AWS_DEFAULT_REGION="${AWS_DEFAULT_REGION:-us-east-1}"

aws_s3() {
    aws --endpoint-url "$ENDPOINT" --no-verify-ssl "$@"
}

if ! command -v aws >/dev/null 2>&1; then
    echo "FAIL: need the aws CLI for the backend probes"
    exit 1
fi

echo "=== cas_delete_test ==="
echo "mountpoint: $MP"
echo "backend:    $ENDPOINT / $BUCKET"
echo

# 1. Upload generation 1 out-of-band.
printf 'generation one\n' > /tmp/cas-delete-v1.txt
if ! aws_s3 s3 cp /tmp/cas-delete-v1.txt "s3://${BUCKET}/${KEY}" >/dev/null 2>&1; then
    echo "FAIL: could not upload generation 1"
    exit 1
fi
ETAG1=$(aws_s3 s3api head-object --bucket "$BUCKET" --key "$KEY" \
    --query 'ETag' --output text 2>/dev/null)
echo "  generation 1 etag: $ETAG1"

# 2. Read it through the mount — that is what makes the mount
#    observe (and remember) the generation the user is looking at.
GOT=$(cat "${MP}/${KEY}" 2>/dev/null)
if [ "$GOT" != "generation one" ]; then
    echo "FAIL: the mount read '$GOT' (expected 'generation one')"
    exit 1
fi
echo "  mount read OK"

# 3. Replace the object out-of-band — a new generation, a new ETag.
printf 'generation two\n' > /tmp/cas-delete-v2.txt
if ! aws_s3 s3 cp /tmp/cas-delete-v2.txt "s3://${BUCKET}/${KEY}" >/dev/null 2>&1; then
    echo "FAIL: could not upload generation 2"
    exit 1
fi
ETAG2=$(aws_s3 s3api head-object --bucket "$BUCKET" --key "$KEY" \
    --query 'ETag' --output text 2>/dev/null)
echo "  generation 2 etag: $ETAG2"
if [ "$ETAG1" = "$ETAG2" ]; then
    echo "FAIL: the replacement did not change the ETag ($ETAG1) — the test cannot tell the generations apart"
    exit 1
fi

# 4. `rm` through the mount must be refused: the object the user
#    saw is gone, and a newer generation took its place.
if rm -f "${MP}/${KEY}" 2>/tmp/cas-delete-rm.err; then
    echo "FAIL: the delete of a changed object succeeded — it must be refused"
    exit 1
fi
echo "  rm refused: $(cat /tmp/cas-delete-rm.err)"

# The new generation must survive the refused delete.
SURVIVED=$(aws_s3 s3api head-object --bucket "$BUCKET" --key "$KEY" \
    --query 'ETag' --output text 2>/dev/null)
if [ "$SURVIVED" != "$ETAG2" ]; then
    echo "FAIL: the replaced generation was deleted (etag now '${SURVIVED}', expected '${ETAG2}')"
    exit 1
fi
echo "  the replaced generation survived"

# 5. The retry deletes the current version — a conflict must not
#    turn into a permanent "cannot delete".
if ! rm -f "${MP}/${KEY}" 2>/tmp/cas-delete-rm2.err; then
    echo "FAIL: the retry did not delete the object"
    cat /tmp/cas-delete-rm2.err
    exit 1
fi

# The retry takes the plain (unconditional) delete path. On an S3
# mount that path is write-behind — the key is handed to the batched
# deleter and the `POST /?delete` lands shortly after `rm` returned.
# Poll for the object to disappear instead of assuming it is already
# gone.
count_key() {
    aws_s3 s3api list-objects-v2 --bucket "$BUCKET" --prefix "$KEY" \
        --output json 2>/dev/null \
        | python3 -c "
import sys, json
key = '${KEY}'
objs = json.load(sys.stdin).get('Contents', [])
print(len([o for o in objs if o.get('Key') == key]))
" 2>/dev/null || echo "-1"
}

REMAINING=1
for _ in $(seq 1 30); do
    REMAINING=$(count_key)
    if [ "$REMAINING" = "0" ]; then
        break
    fi
    sleep 0.5
done
if [ "${REMAINING:-1}" != "0" ]; then
    echo "FAIL: the bucket still holds ${REMAINING} object(s) named ${KEY}"
    exit 1
fi

rm -f /tmp/cas-delete-v1.txt /tmp/cas-delete-v2.txt /tmp/cas-delete-rm.err /tmp/cas-delete-rm2.err

echo
echo "PASS: the changed object was not deleted; the retry removed the current version"
exit 0
