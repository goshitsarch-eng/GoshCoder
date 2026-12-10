#!/usr/bin/env python3
"""Stands in for a test run that goes on writing its output: every few
hundredths of a second it appends to a log, rewrites a result and now and then
adds a file, all under the directory it is given.

    output_writer.py <directory> <seconds>

It stops when a file called `stop` appears in that directory, when the
directory goes, or when the seconds are up, whichever is first."""
import os, sys, time

directory, seconds = sys.argv[1], float(sys.argv[2])
end = time.time() + seconds
count = 0
try:
    while time.time() < end and not os.path.exists(os.path.join(directory, "stop")):
        count += 1
        with open(os.path.join(directory, "dirsan.log"), "a") as log:
            log.write("guest case %d ok\n" % count)
        with open(os.path.join(directory, "sanitizer-suite-r3.json"), "w") as result:
            result.write('{"cases": %d}\n' % count)
        if count % 10 == 0:
            with open(os.path.join(directory, "case-%d.bin" % count), "w") as case:
                case.write("x" * count)
        time.sleep(0.02)
except OSError:
    pass
