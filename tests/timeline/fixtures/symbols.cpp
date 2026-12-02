#include <cstdint>

namespace symbol_fixture {
__attribute__((noinline)) std::uint64_t symbol_cpp_target(std::uint64_t value) {
    volatile std::uint64_t result = value;
    for (unsigned int i = 0; i < 1000; i++) {
        result = result * 33 + i;
    }
    return result;
}
}

int main() {
    return symbol_fixture::symbol_cpp_target(41) == 0;
}
