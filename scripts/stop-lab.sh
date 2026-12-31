#!/bin/sh
# ends every servegitd inside this container (only ours run there)
for p in /proc/[0-9]*; do case $(readlink "$p/exe") in */servegitd*) kill -9 "${p#/proc/}";; esac; done; true
