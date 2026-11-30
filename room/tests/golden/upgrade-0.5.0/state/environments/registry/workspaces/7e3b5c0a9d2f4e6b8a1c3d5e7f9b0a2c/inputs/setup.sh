#!/bin/sh
set -eu
. /job/user-env.sh
cd /workspace
if [ "$1" = first ]; then
  :
  /bin/sh -c 'echo created > /workspace/.created'
fi
