// Tells VRScreenCap when the graphics card has drawn a frame.
//
// UU3D sets Local\KatangaFrameReady as soon as the draws of a frame are submitted.
// The card may finish them many milliseconds later, and a viewer that copies the
// shared image right away then gets the previous frame, or one new and one old eye.
// This plugin sets Local\KatangaFrameDrawn once the card is really done.
//
// UU3D calls plugins on every present, after it has submitted those draws. A fence
// signal queued now is therefore reached right behind them.
//
// Not for UU3D's frame generation on D3D12: it submits some frames after calling the
// plugins. UU3D's own signal waits for the card in that case.

#include <windows.h>

#include <d3d11_4.h>
#include <d3d12.h>
#include <wrl/client.h>

#include <uevr/API.h>

using Microsoft::WRL::ComPtr;

namespace {

HANDLE g_drawn = nullptr; // auto-reset, like KatangaFrameReady
const UEVR_PluginInitializeParam* g_uu3d = nullptr;

struct Fence {
    void* device = nullptr; // it was made for this device and queue
    void* queue = nullptr;
    UINT64 value = 0;

    ComPtr<ID3D11DeviceContext4> context11;
    ComPtr<ID3D11Fence> fence11;

    ComPtr<ID3D12CommandQueue> queue12;
    ComPtr<ID3D12Fence> fence12;
};

// Only used on the thread that presents. Never destroyed: when the game ends, Direct3D
// may be gone before this DLL.
Fence& g_fence = *new Fence;

HRESULT create_fence(const UEVR_RendererData& renderer) {
    g_fence = {};
    g_fence.device = renderer.device;
    g_fence.queue = renderer.command_queue;

    if (renderer.renderer_type == UEVR_RENDERER_D3D11) {
        auto* device = static_cast<ID3D11Device*>(renderer.device);
        ComPtr<ID3D11DeviceContext> context;
        device->GetImmediateContext(&context);
        HRESULT hr = context.As(&g_fence.context11);
        ComPtr<ID3D11Device5> device5;
        if (SUCCEEDED(hr)) {
            hr = device->QueryInterface(IID_PPV_ARGS(&device5));
        }
        if (SUCCEEDED(hr)) {
            hr = device5->CreateFence(0, D3D11_FENCE_FLAG_NONE, IID_PPV_ARGS(&g_fence.fence11));
        }
        return hr;
    }

    if (renderer.command_queue == nullptr) {
        return E_POINTER;
    }
    g_fence.queue12 = static_cast<ID3D12CommandQueue*>(renderer.command_queue);
    return static_cast<ID3D12Device*>(renderer.device)
        ->CreateFence(0, D3D12_FENCE_FLAG_NONE, IID_PPV_ARGS(&g_fence.fence12));
}

// Has the event set when the card reaches this point of the frame.
bool signal_on_gpu() {
    const UINT64 value = g_fence.value + 1;
    HRESULT hr = E_FAIL;
    if (g_fence.fence11 != nullptr) {
        hr = g_fence.context11->Signal(g_fence.fence11.Get(), value);
        if (SUCCEEDED(hr)) {
            // Otherwise the signal waits for the next time the game submits something.
            g_fence.context11->Flush();
            hr = g_fence.fence11->SetEventOnCompletion(value, g_drawn);
        }
    } else if (g_fence.fence12 != nullptr) {
        hr = g_fence.queue12->Signal(g_fence.fence12.Get(), value);
        if (SUCCEEDED(hr)) {
            hr = g_fence.fence12->SetEventOnCompletion(value, g_drawn);
        }
    }
    g_fence.value = value;
    return SUCCEEDED(hr);
}

void on_present() {
    const auto& renderer = *g_uu3d->renderer;
    if (renderer.device != nullptr &&
        (g_fence.device != renderer.device || g_fence.queue != renderer.command_queue)) {
        const HRESULT hr = create_fence(renderer);
        if (SUCCEEDED(hr)) {
            g_uu3d->functions->log_info("[KatangaFrameDrawn] Signalling when the GPU has drawn a frame");
        } else {
            g_uu3d->functions->log_error("[KatangaFrameDrawn] No fence (0x%x), signalling right away",
                                         static_cast<unsigned>(hr));
        }
    }
    if (!signal_on_gpu()) {
        // As early as UU3D's own signal, but a viewer must not wait forever.
        SetEvent(g_drawn);
    }
}

void on_device_reset() {
    g_fence = {};
}

} // namespace

extern "C" __declspec(dllexport) void uevr_plugin_required_version(UEVR_PluginVersion* version) {
    // Everything used here has been there since 2.0. Both backends of UU3D refuse
    // plugins that ask for a newer version than their own.
    version->major = UEVR_PLUGIN_VERSION_MAJOR;
    version->minor = 0;
    version->patch = 0;
}

extern "C" __declspec(dllexport) bool uevr_plugin_initialize(const UEVR_PluginInitializeParam* param) {
    if (g_drawn == nullptr) {
        return false;
    }
    g_uu3d = param;
    return param->callbacks->on_present(on_present) && param->callbacks->on_device_reset(on_device_reset);
}

BOOL WINAPI DllMain(HINSTANCE, DWORD reason, LPVOID process_ends) {
    if (reason == DLL_PROCESS_ATTACH) {
        // This early, so that it exists before UU3D shares its first image: viewers
        // look for it then.
        g_drawn = CreateEventW(nullptr, FALSE, FALSE, L"Local\\KatangaFrameDrawn");
    } else if (reason == DLL_PROCESS_DETACH && process_ends == nullptr && g_drawn != nullptr) {
        CloseHandle(g_drawn);
    }
    return TRUE;
}
