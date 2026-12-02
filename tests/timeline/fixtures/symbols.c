#include <stdint.h>

__attribute__((noinline)) uint64_t symbol_fixture_c_target(uint64_t value) {
    volatile uint64_t result = value;
    for (unsigned int i = 0; i < 1000; i++) {
        result = result * 33 + i;
    }
    return result;
}

#ifndef SYMBOL_DSO
int main(void) {
    return symbol_fixture_c_target(41) == 0;
}
#endif
