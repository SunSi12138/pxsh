#pragma once
#include <string>
#include <vector>
#include <stdexcept>

namespace pxsh {
struct Target {
    std::string host, shell, cwd;
};
}
