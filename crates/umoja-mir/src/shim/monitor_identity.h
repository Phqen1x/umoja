#pragma once
#include <functional>
#include <string>

namespace mir { class Server; }

namespace umoja_identity {
// fastest_refresh is told the refresh rate in Hz of the fastest monitor in use
// after each display configuration.
void install(mir::Server& server, std::function<void(double)> fastest_refresh);
// Vendor, model and serial number of the monitor on a connector; empty if
// it doesn't say, or if another connected monitor says the same.
std::string of(std::string const& connector);
}
