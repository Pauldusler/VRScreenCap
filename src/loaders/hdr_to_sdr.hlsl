// Undoes how Windows composes SDR content on an HDR desktop: scRGB, with SDR
// white raised to the brightness the user picked.

Texture2D<float4> desktop : register(t0);

cbuffer Params : register(b0) {
    float sdr_white; // In scRGB units, 1.0 = 80 nits.
};

float4 vs_main(uint id : SV_VertexID) : SV_Position {
    float2 corner = float2((id << 1) & 2, id & 2);
    return float4(corner * float2(2, -2) + float2(-1, 1), 0, 1);
}

float4 ps_main(float4 position : SV_Position) : SV_Target {
    float3 color = saturate(desktop.Load(int3(position.xy, 0)).rgb / sdr_white);
    float3 srgb = color <= 0.0031308
        ? color * 12.92
        : 1.055 * pow(color, 1.0 / 2.4) - 0.055;
    return float4(srgb, 1);
}
