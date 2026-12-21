# gpui-pre-windows 0.3.12 parcheado

Copia de `gpui-pre-windows` 0.3.12 (crates.io) con soporte nativo zero-copy para
`PrimitiveBatch::Surfaces` (`PaintSurface`) en Direct3D 11 mediante handles DXGI compartidos.

## Cambios aplicados

1. **`src/shaders.hlsl` & `build.rs`**:
   - Añadido shader `surface_vertex` / `surface_fragment` (`ShaderModule::Surface`) con soporte
     de `bounds`, `content_mask` (`SV_ClipDistance`) y filtro bicúbico Catmull-Rom de 5 muestras
     sobre texturas `DXGI_FORMAT_B8G8R8A8_UNORM` sin inversión de canales.
2. **`src/directx_renderer.rs`**:
   - Implementado `DirectXRenderer::draw_surfaces` abriendo `WindowsDxgiSurface::shared_handle`
     vía `ID3D11Device::OpenSharedResource::<ID3D11Texture2D>` y cacheando `(texture, SRV)` por
     handle (con limpieza en `handle_device_lost_impl` y límite de caché de 16 entradas).
   - Añadido sampler dedicado `surface_sampler` con `D3D11_TEXTURE_ADDRESS_CLAMP`.
