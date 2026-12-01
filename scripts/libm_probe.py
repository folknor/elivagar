"""Hash the host libm's results for the transcendentals elivagar's OSM path uses.

Prints one digest line per function (sha256 over the raw f64 bits of each
result), so two hosts can be compared by eye: equal lines mean the host
libm agrees bit-for-bit on these inputs. The library no longer calls the
host libm (crates/lib/src/geometry/math.rs); this probe shows whether two
hosts would have disagreed. Run with `python3 -I scripts/libm_probe.py`
locally, or feed it to a remote `python3 -I -` over stdin.
"""

import hashlib
import math
import struct

N = 200_000


def digest(fn, xs):
    h = hashlib.sha256()
    for x in xs:
        h.update(struct.pack("<d", fn(x)))
    return h.hexdigest()[:16]


lat = [(-1.4844222297453324 + 2.9688444594906648 * i / N) for i in range(N + 1)]
u = [(-3.0 + 6.0 * i / N) for i in range(N + 1)]
small = [(1e-9 + 0.9 * i / N) for i in range(N + 1)]
pos = [(0.01 + 40.0 * i / N) for i in range(N + 1)]

print("tan", digest(math.tan, lat))
print("cos", digest(math.cos, lat))
print("log", digest(math.log, pos))
print("tanh", digest(math.tanh, u))
print("atanh", digest(math.atanh, small))
print("sinh", digest(math.sinh, u))
print("atan", digest(math.atan, u))
