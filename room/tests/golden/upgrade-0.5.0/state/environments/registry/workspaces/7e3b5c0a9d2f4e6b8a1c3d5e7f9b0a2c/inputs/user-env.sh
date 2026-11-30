# Frozen literal guest environment.
export HOME='/home/1000'
export LOGNAME='kai'
export PATH='/opt/kai/server/bin/remote-cli:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin'
export SAMPLE_MARKER='upgrade-0.5.0'
export SHELL='/job/login.sh'
export USER='kai'
if [ -r /job/session-env.sh ]; then . /job/session-env.sh; fi
