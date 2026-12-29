// Plays UU3D: loads the plugin, keeps the graphics card busy and checks that the
// event comes once per present, and not before the card is done.
//
//   plugin-test <d3d11|d3d12> <path of KatangaFrameDrawn.dll>

#include <windows.h>

#include <chrono>
#include <cstdarg>
#include <cstdio>
#include <string_view>

#include <d3d11.h>
#include <d3d12.h>
#include <wrl/client.h>

#include <uevr/API.h>

using Microsoft::WRL::ComPtr;

namespace {

constexpr UINT BUFFER_BYTES = 128u << 20;
constexpr int COPIES = 60; // some 10 ms of work
constexpr int FRAMES = 30;

UEVR_OnPresentCb g_on_present = nullptr;
UEVR_OnDeviceResetCb g_on_device_reset = nullptr;
int g_errors = 0;

#define CHECK(condition)                                               \
    do {                                                               \
        if (!(condition)) {                                            \
            std::printf("line %d failed: %s\n", __LINE__, #condition); \
            std::exit(1);                                              \
        }                                                              \
    } while (false)

void log_line(const char* format, ...) {
    va_list arguments;
    va_start(arguments, format);
    std::vprintf(format, arguments);
    va_end(arguments);
    std::printf("\n");
}

void log_error(const char* format, ...) {
    ++g_errors;
    std::printf("error: %s\n", format);
}

struct Game {
    UEVR_RendererData renderer{};
    virtual ~Game() = default;
    virtual void submit_work() = 0;
    virtual bool work_is_done() = 0;
};

struct Game11 : Game {
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    ComPtr<ID3D11Buffer> buffers[2];
    ComPtr<ID3D11Query> done;

    Game11() {
        CHECK(SUCCEEDED(D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr, 0, nullptr, 0,
                                          D3D11_SDK_VERSION, &device, nullptr, &context)));
        const CD3D11_BUFFER_DESC description(BUFFER_BYTES, D3D11_BIND_VERTEX_BUFFER);
        for (auto& buffer : buffers) {
            CHECK(SUCCEEDED(device->CreateBuffer(&description, nullptr, &buffer)));
        }
        const CD3D11_QUERY_DESC query(D3D11_QUERY_EVENT);
        CHECK(SUCCEEDED(device->CreateQuery(&query, &done)));
        renderer.renderer_type = UEVR_RENDERER_D3D11;
        renderer.device = device.Get();
    }

    void submit_work() override {
        for (int i = 0; i < COPIES; ++i) {
            context->CopyResource(buffers[i % 2].Get(), buffers[(i + 1) % 2].Get());
        }
        context->End(done.Get());
        context->Flush();
    }

    bool work_is_done() override {
        return context->GetData(done.Get(), nullptr, 0, D3D11_ASYNC_GETDATA_DONOTFLUSH) == S_OK;
    }
};

struct Game12 : Game {
    ComPtr<ID3D12Device> device;
    ComPtr<ID3D12CommandQueue> queue;
    ComPtr<ID3D12CommandAllocator> allocator;
    ComPtr<ID3D12GraphicsCommandList> list;
    ComPtr<ID3D12Resource> buffers[2];
    ComPtr<ID3D12Fence> done;
    UINT64 frame = 0;

    Game12() {
        CHECK(SUCCEEDED(D3D12CreateDevice(nullptr, D3D_FEATURE_LEVEL_11_0, IID_PPV_ARGS(&device))));
        const D3D12_COMMAND_QUEUE_DESC description{};
        CHECK(SUCCEEDED(device->CreateCommandQueue(&description, IID_PPV_ARGS(&queue))));
        CHECK(SUCCEEDED(device->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT, IID_PPV_ARGS(&allocator))));

        D3D12_HEAP_PROPERTIES heap{};
        heap.Type = D3D12_HEAP_TYPE_DEFAULT;
        D3D12_RESOURCE_DESC buffer_description{};
        buffer_description.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
        buffer_description.Width = BUFFER_BYTES;
        buffer_description.Height = buffer_description.DepthOrArraySize = buffer_description.MipLevels = 1;
        buffer_description.SampleDesc.Count = 1;
        buffer_description.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
        for (auto& buffer : buffers) {
            CHECK(SUCCEEDED(device->CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &buffer_description,
                                                            D3D12_RESOURCE_STATE_COMMON, nullptr,
                                                            IID_PPV_ARGS(&buffer))));
        }

        // Always the same list. The barriers keep the copies in order.
        CHECK(SUCCEEDED(device->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, allocator.Get(), nullptr,
                                                  IID_PPV_ARGS(&list))));
        const auto change = [&](int buffer, D3D12_RESOURCE_STATES before, D3D12_RESOURCE_STATES after) {
            D3D12_RESOURCE_BARRIER barrier{};
            barrier.Transition = {buffers[buffer].Get(), D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, before, after};
            list->ResourceBarrier(1, &barrier);
        };
        for (int i = 0; i < COPIES; ++i) {
            const int target = i % 2;
            change(target, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST);
            change(1 - target, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_SOURCE);
            list->CopyResource(buffers[target].Get(), buffers[1 - target].Get());
            change(target, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON);
            change(1 - target, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON);
        }
        CHECK(SUCCEEDED(list->Close()));
        CHECK(SUCCEEDED(device->CreateFence(0, D3D12_FENCE_FLAG_NONE, IID_PPV_ARGS(&done))));
        renderer.renderer_type = UEVR_RENDERER_D3D12;
        renderer.device = device.Get();
        renderer.command_queue = queue.Get();
    }

    void submit_work() override {
        ID3D12CommandList* lists[] = {list.Get()};
        queue->ExecuteCommandLists(1, lists);
        CHECK(SUCCEEDED(queue->Signal(done.Get(), ++frame)));
    }

    bool work_is_done() override { return done->GetCompletedValue() >= frame; }
};

void play(Game& game, UEVR_RendererData& renderer, HANDLE drawn) {
    using Clock = std::chrono::steady_clock;
    renderer = game.renderer;
    double shortest = 1e9;
    for (int frame = 0; frame < FRAMES; ++frame) {
        if (frame == FRAMES / 2) {
            g_on_device_reset();
        }
        game.submit_work();
        g_on_present();
        const auto submitted = Clock::now();
        // UU3D would signal here.
        CHECK(!game.work_is_done());
        CHECK(WaitForSingleObject(drawn, 1000) == WAIT_OBJECT_0);
        const std::chrono::duration<double, std::milli> lag = Clock::now() - submitted;
        CHECK(game.work_is_done());
        CHECK(WaitForSingleObject(drawn, 0) == WAIT_TIMEOUT); // only once
        shortest = lag.count() < shortest ? lag.count() : shortest;
    }
    std::printf("%d frames, drawn at least %.1f ms after they were submitted\n", FRAMES, shortest);
    CHECK(shortest > 1.0); // too little work proves nothing
}

template <typename T> void run(UEVR_RendererData& renderer, HANDLE drawn) {
    // The second game stands for a device that was created again.
    T first;
    play(first, renderer, drawn);
    T second;
    play(second, renderer, drawn);
}

} // namespace

int main(int count, char** arguments) {
    CHECK(count == 3);
    const HMODULE plugin = LoadLibraryA(arguments[2]);
    CHECK(plugin != nullptr);
    // Viewers look for it before the first frame.
    const HANDLE drawn = OpenEventW(SYNCHRONIZE, FALSE, L"Local\\KatangaFrameDrawn");
    CHECK(drawn != nullptr);

    UEVR_PluginVersion version{-1, -1, -1};
    reinterpret_cast<UEVR_PluginRequiredVersionFn>(GetProcAddress(plugin, "uevr_plugin_required_version"))(&version);
    CHECK(version.major == 2 && version.minor <= 39);

    UEVR_RendererData renderer{};
    UEVR_PluginFunctions functions{};
    functions.log_info = log_line;
    functions.log_warn = log_line;
    functions.log_error = log_error;
    UEVR_PluginCallbacks callbacks{};
    callbacks.on_present = [](UEVR_OnPresentCb callback) { return (g_on_present = callback) != nullptr; };
    callbacks.on_device_reset = [](UEVR_OnDeviceResetCb callback) { return (g_on_device_reset = callback) != nullptr; };
    UEVR_PluginInitializeParam param{};
    param.functions = &functions;
    param.callbacks = &callbacks;
    param.renderer = &renderer;
    CHECK(reinterpret_cast<UEVR_PluginInitializeFn>(GetProcAddress(plugin, "uevr_plugin_initialize"))(&param));

    if (std::string_view(arguments[1]) == "d3d12") {
        run<Game12>(renderer, drawn);
    } else {
        run<Game11>(renderer, drawn);
    }
    CHECK(g_errors == 0);

    // Without a fence, it has to signal at once instead of never.
    renderer = {UEVR_RENDERER_D3D12, renderer.device, nullptr, nullptr};
    if (std::string_view(arguments[1]) == "d3d12") {
        g_on_present();
        CHECK(WaitForSingleObject(drawn, 0) == WAIT_OBJECT_0);
        CHECK(g_errors == 1);
    }
    std::printf("ok\n");
    return 0;
}
