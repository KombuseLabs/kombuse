#!/bin/sh
. /job/user-env.sh
exec /bin/bash --noprofile --rcfile /job/bashrc.sh "$@"
