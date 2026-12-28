#pragma once
#include <string>

namespace mir { class Server; }

namespace umoja_identity {
void install(mir::Server& server);
// Vendor, model and serial number of the monitor on a connector; empty if
// it doesn't say, or if another connected monitor says the same.
std::string of(std::string const& connector);
}
