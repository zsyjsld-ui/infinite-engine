#pragma once
#include "infinite_assets.h"
#include <atomic>
#include <windows.h>
#include <winrt/Windows.Networking.Connectivity.h>

// Optional C++17 helper for Windows 10+. Link WindowsApp.lib and User32.lib.
// Keep one instance per game. The game thread never calls WinRT.
class InfiniteAssetNetwork final {
    std::atomic<ULONGLONG> valid_until{0};
public:
    // Run once per second and on network changes on a WinRT-initialized worker.
    void refresh() noexcept {
        using namespace winrt::Windows::Networking::Connectivity;
        bool allowed = false;
        try {
            auto profile = NetworkInformation::GetInternetConnectionProfile();
            if (profile && !profile.IsWwanConnectionProfile() &&
                profile.GetNetworkConnectivityLevel() == NetworkConnectivityLevel::InternetAccess) {
                auto cost = profile.GetConnectionCost();
                allowed = cost && cost.NetworkCostType() == NetworkCostType::Unrestricted &&
                    !cost.Roaming() && !cost.OverDataLimit() && !cost.ApproachingDataLimit();
            }
        } catch (...) {
            // Unknown connection cost is treated as metered.
        }
        valid_until.store(allowed ? GetTickCount64() + 1500 : 0);
    }

    // Report only the game's own connection, combat and stalled-input flags.
    uint32_t flags(uint32_t game) const noexcept {
        DWORD process = 0;
        GetWindowThreadProcessId(GetForegroundWindow(), &process);
        game &= IE_CONNECTED | IE_IN_COMBAT | IE_INPUT_STALLED | IE_METERED;
        if (process == GetCurrentProcessId()) game |= IE_FOREGROUND;
        if (GetTickCount64() >= valid_until.load()) game |= IE_METERED;
        return game;
    }
};
