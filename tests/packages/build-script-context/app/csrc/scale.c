// SPDX-License-Identifier: (MIT OR Apache-2.0)
#include <stdint.h>
#include "factor.h"

// FACTOR comes from the include directory, OFFSET from a flag.
int64_t scale(int64_t x) {
    return x * FACTOR + OFFSET;
}
