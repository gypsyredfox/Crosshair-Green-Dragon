// Screen picture (BGRA) to video picture (NV12, BT.709, limited range). One dispatch covers the whole picture; when the
// mouse pointer is visible a second, tiny one redoes only the blocks under it. Compiled by tools/shader.py into nv12.cso.
Texture2D<float4> src : register(t0);
StructuredBuffer<float4> ptr : register(t1); // pointer picture, row by row
RWTexture2D<float> luma : register(u0);
RWTexture2D<float2> chroma : register(u1);
SamplerState smp : register(s0);
cbuffer C : register(b0) {
    float2 uvx;     // source uv = origin + x * uvx + y * uvy, in output pixels (carries scale and rotation)
    float2 uvy;
    float2 origin;
    uint2 size;     // output size
    int2 pmin;      // pointer rectangle in output pixels
    float2 pscale;  // output pixel to pointer texel
    uint2 first;    // first block of this dispatch
    uint2 psize;    // pointer size in texels
    float2 tap;     // quarter of a source footprint, for the 4-tap reduction
    uint mode;      // 1 = same size as the screen, 2 = has pointer
};
static const float3 KY = float3(0.18259, 0.61423, 0.06201), KU = float3(-0.10064, -0.33857, 0.43922), KV = float3(0.43922, -0.39894, -0.04027);

float3 screen(uint2 p) {
    float3 r = 0;
    if (mode & 1) {
        r = src.Load(int3(p, 0)).rgb;
    } else {
        float2 c = p + 0.5, uv = origin + c.x * uvx + c.y * uvy;
        if (all(uv >= 0) && all(uv <= 1)) {
            float2 a = tap.x * uvx, b = tap.y * uvy;
            r = 0.25 * (src.SampleLevel(smp, uv - a - b, 0).rgb + src.SampleLevel(smp, uv + a - b, 0).rgb + src.SampleLevel(smp, uv - a + b, 0).rgb + src.SampleLevel(smp, uv + a + b, 0).rgb);
        }
    }
    return r;
}
float3 pixel(uint2 p) {
    float3 c = screen(p);
    if (mode & 2) {
        int2 t = int2(floor((int2(p) - pmin) * pscale));
        if (all(t >= 0) && all(t < int2(psize))) {
            float4 m = ptr[t.y * psize.x + t.x];
            // alpha 0..1 blends; above 1 marks "invert what is behind" (the text cursor).
            c = m.a > 1.5 ? 1 - c : lerp(c, m.rgb, m.a);
        }
    }
    return c;
}
[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint2 q = id.xy + first * 8, p = q * 2;
    if (any(p >= size)) return;
    float3 a = pixel(p), b = pixel(p + uint2(1, 0)), c = pixel(p + uint2(0, 1)), d = pixel(p + uint2(1, 1));
    luma[p] = dot(a, KY) + 0.06275;
    luma[p + uint2(1, 0)] = dot(b, KY) + 0.06275;
    luma[p + uint2(0, 1)] = dot(c, KY) + 0.06275;
    luma[p + uint2(1, 1)] = dot(d, KY) + 0.06275;
    float3 m = 0.25 * (a + b + c + d);
    chroma[q] = float2(dot(m, KU), dot(m, KV)) + 0.50196;
}
