// Which monitor is on which connector, from the EDID Mir has read, and the
// refresh rate each one runs at.
//
// A connector's name isn't enough to know a monitor again: a dock's monitors
// can come back as DisplayPort-10 and -11 after being DisplayPort-8 and -9.
// MirAL's Output has the name only, so this listens to Mir's own display
// configuration. MirAL also doesn't call advise_output_update() when only the
// refresh rate changes: Settings went on showing the old rate, and wrote it
// back with the next change.
#include "monitor_identity.h"
#include "umoja_shim.h"

#include <mir/executor.h>
#include <mir/graphics/display_configuration.h>
#include <mir/graphics/display_configuration_observer.h>
#include <mir/observer_registrar.h>
#include <mir/server.h>

#include <algorithm>
#include <map>
#include <memory>
#include <mutex>

namespace mg = mir::graphics;

namespace {
std::mutex mutex;
std::map<std::string, std::string> identities; // connector -> monitor

std::string identity(mg::DisplayInfo const& info) {
    if (!info.model && !info.product_code) return {};
    std::string id = info.vendor.value_or("") + "/" + info.model.value_or("") + "/" +
                     (info.product_code ? std::to_string(*info.product_code) : "") + "/" + info.serial.value_or("") +
                     "/" + (info.serial_number ? std::to_string(*info.serial_number) : "");
    for (auto& c : id)
        if (static_cast<unsigned char>(c) < 0x20) c = ' ';
    return id;
}

std::function<void(double)> tell_fastest;

void read_refresh(mg::DisplayConfiguration const& config) {
    double fastest = 0;
    config.for_each_output([&](mg::DisplayConfigurationOutput const& o) {
        if (!o.connected || !o.used || o.current_mode_index >= o.modes.size()) return;
        auto const hz = o.modes[o.current_mode_index].vrefresh_hz;
        fastest = std::max(fastest, hz);
        umoja_output_refresh(o.name.c_str(), hz);
    });
    if (fastest > 0 && tell_fastest) tell_fastest(fastest);
}

void read(mg::DisplayConfiguration const& config) {
    read_refresh(config);
    std::map<std::string, std::string> now;
    std::map<std::string, int> seen;
    config.for_each_output([&](mg::DisplayConfigurationOutput const& o) {
        if (!o.connected) return;
        auto const id = identity(o.display_info);
        if (id.empty()) return;
        now[o.name] = id;
        ++seen[id];
    });
    std::string lines;
    for (auto it = now.begin(); it != now.end();) {
        // Two alike without serial numbers: only the connector tells them apart.
        if (seen[it->second] > 1) {
            it = now.erase(it);
            continue;
        }
        lines += it->first + "\t" + it->second + "\n";
        ++it;
    }
    {
        std::lock_guard lock{mutex};
        identities = std::move(now);
    }
    umoja_monitor_identities(lines.c_str());
}

struct Observer : mg::DisplayConfigurationObserver {
    using Config = std::shared_ptr<mg::DisplayConfiguration const>;
    using Session = std::shared_ptr<mir::scene::Session>;
    void initial_configuration(Config const& config) override { read(*config); }
    void configuration_applied(Config const& config) override { read(*config); }
    void base_configuration_updated(Config const&) override {}
    void session_configuration_applied(Session const&, std::shared_ptr<mg::DisplayConfiguration> const&) override {}
    void session_configuration_removed(Session const&) override {}
    void configuration_failed(Config const&, std::exception const&) override {}
    void catastrophic_configuration_error(Config const&, std::exception const&) override {}
    void configuration_updated_for_session(Session const&, Config const&) override {}
};
std::shared_ptr<Observer> observer;
}

void umoja_identity::install(mir::Server& server, std::function<void(double)> fastest_refresh) {
    tell_fastest = std::move(fastest_refresh);
    server.add_init_callback([&server] {
        observer = std::make_shared<Observer>();
        server.the_display_configuration_observer_registrar()->register_interest(observer, mir::immediate_executor);
    });
}

std::string umoja_identity::of(std::string const& connector) {
    std::lock_guard lock{mutex};
    auto const it = identities.find(connector);
    return it != identities.end() ? it->second : std::string{};
}
