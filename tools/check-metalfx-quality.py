"""Compare the two macOS upscalers with a known SDR luma reference, without opening a window.

Run on Apple Silicon with PyObjC (Metal and MetalFX), Pillow and NumPy.
"""
import argparse
import json
from pathlib import Path
from statistics import median

import Metal as M
import MetalFX as FX
import numpy as np
from PIL import Image, ImageDraw, ImageFont


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--output", required=True, type=Path)
args = parser.parse_args()
args.output.mkdir(parents=True, exist_ok=True)

# Use the same video-range luma conversion, clamp-to-edge linear sampler and pixel
# centres as Player.m. The synthetic reference is achromatic (neutral NV12 chroma).
source = """
#include <metal_stdlib>
using namespace metal;
kernel void displayLuma(texture2d<float, access::sample> input [[texture(0)]],
                        texture2d<float, access::write> output [[texture(1)]],
                        uint2 pos [[thread_position_in_grid]]) {
    constexpr sampler s(coord::normalized, address::clamp_to_edge, filter::linear);
    float2 uv=(float2(pos)+0.5)/float2(output.get_width(),output.get_height());
    float y=(input.sample(s,uv).r*255.0-16.0)/219.0;
    output.write(float4(y,y,y,1),pos);
}
"""
small = (1920, 1080)
full = (2560, 1440)
device = M.MTLCreateSystemDefaultDevice()
if not device or not FX.MTLFXSpatialScalerDescriptor.supportsDevice_(device):
    raise SystemExit("MetalFX Spatial is unavailable on this device")
queue = device.newCommandQueue()
library, error = device.newLibraryWithSource_options_error_(source, None, None)
if not library:
    raise RuntimeError(error)
pipeline, error = device.newComputePipelineStateWithFunction_error_(library.newFunctionWithName_("displayLuma"), None)
if not pipeline:
    raise RuntimeError(error)


def texture(size, fmt, usage, storage):
    desc = M.MTLTextureDescriptor.texture2DDescriptorWithPixelFormat_width_height_mipmapped_(fmt, *size, False)
    desc.setUsage_(usage)
    desc.setStorageMode_(storage)
    result = device.newTextureWithDescriptor_(desc)
    if not result:
        raise RuntimeError(f"could not allocate texture {size}")
    return result


config = FX.MTLFXSpatialScalerDescriptor.new()
config.setInputWidth_(small[0])
config.setInputHeight_(small[1])
config.setOutputWidth_(full[0])
config.setOutputHeight_(full[1])
config.setColorTextureFormat_(M.MTLPixelFormatBGRA8Unorm)
config.setOutputTextureFormat_(M.MTLPixelFormatBGRA8Unorm)
config.setColorProcessingMode_(FX.MTLFXSpatialScalerColorProcessingModePerceptual)
fx = config.newSpatialScalerWithDevice_(device)
if not fx:
    raise RuntimeError("could not create the MetalFX Spatial scaler")
fx.setInputContentWidth_(small[0])
fx.setInputContentHeight_(small[1])
upload = texture(small, M.MTLPixelFormatR8Unorm, M.MTLTextureUsageShaderRead, M.MTLStorageModeShared)
color = texture(small, M.MTLPixelFormatBGRA8Unorm, fx.colorTextureUsage() | M.MTLTextureUsageShaderWrite, M.MTLStorageModePrivate)
output = texture(full, M.MTLPixelFormatBGRA8Unorm, fx.outputTextureUsage() | M.MTLTextureUsageShaderWrite, M.MTLStorageModePrivate)
fx.setColorTexture_(color)
fx.setOutputTexture_(output)
readback = device.newBufferWithLength_options_(full[0]*full[1]*4, M.MTLResourceStorageModeShared)


def render(use_fx):
    command = queue.commandBuffer()
    encoder = command.computeCommandEncoder()
    encoder.setComputePipelineState_(pipeline)
    encoder.setTexture_atIndex_(upload, 0)
    encoder.setTexture_atIndex_(color if use_fx else output, 1)
    encoder.dispatchThreads_threadsPerThreadgroup_(M.MTLSizeMake(*(small if use_fx else full), 1), M.MTLSizeMake(16, 16, 1))
    encoder.endEncoding()
    if use_fx:
        fx.encodeToCommandBuffer_(command)
    copy = command.blitCommandEncoder()
    copy.copyFromTexture_sourceSlice_sourceLevel_sourceOrigin_sourceSize_toBuffer_destinationOffset_destinationBytesPerRow_destinationBytesPerImage_(
        output, 0, 0, M.MTLOriginMake(0, 0, 0), M.MTLSizeMake(*full, 1),
        readback, 0, full[0]*4, full[0]*full[1]*4)
    copy.endEncoding()
    command.commit()
    command.waitUntilCompleted()
    if command.error():
        raise RuntimeError(command.error())
    data = np.frombuffer(readback.contents().as_buffer(readback.length()), np.uint8).reshape(full[1], full[0], 4)
    # BGRA texture, display-referred BT.709 luma (exclude alpha).
    return data[:, :, :3] @ np.array([0.0722, 0.7152, 0.2126], dtype=np.float32)


def scene(phase):
    y, x = np.ogrid[:full[1], :full[0]]
    v = 78 + 26*np.sin((y+phase)/111) + 22*np.cos((x+phase)/79) + 8*np.sin((x+y)/5)
    image = Image.fromarray(np.uint8(v))
    draw = ImageDraw.Draw(image)
    for i in range(-5, 10):
        draw.line((full[0]//2+phase, 500, i*287+phase, full[1]), fill=136, width=3)
    for i in range(12):
        x0, y0 = i*238+phase, 370+(i*127)%410
        draw.polygon([(x0, y0-74), (x0+59, y0), (x0+40, y0+95), (x0+28, y0+8), (x0-38, y0+31)], fill=35)
        draw.line((x0-6, y0-57, x0+39, y0-1), fill=167, width=2)
    draw.line((1263, 720, 1297, 720), fill=239, width=2)
    draw.line((1280, 703, 1280, 737), fill=239, width=2)
    draw.text((100, 1265), "124 HP     17 / 30     00:37", font=ImageFont.load_default(size=36), fill=245)
    return image


results = []
for phase in (0, 7, 19, 37):
    original = scene(phase)
    low = np.asarray(original.resize(small, Image.Resampling.LANCZOS), dtype=np.float32)
    video = np.rint(16.0 + low * (219.0 / 255)).astype(np.uint8)
    upload.replaceRegion_mipmapLevel_withBytes_bytesPerRow_(
        M.MTLRegionMake2D(0, 0, *small), 0, video.tobytes(), small[0])
    reference = np.asarray(original, dtype=np.float32)
    # Weight edges separately: a large smooth background can dominate whole-image PSNR.
    edges = np.zeros(reference.shape, dtype=bool)
    edges[:, 1:] |= np.abs(np.diff(reference, axis=1)) > 16
    edges[1:] |= np.abs(np.diff(reference, axis=0)) > 16
    frame = {}
    for name in ("linear", "metalFX"):
        reconstruction = render(name == "metalFX")
        error = np.square(reconstruction - reference)
        frame[name] = {label:float(10*np.log10(255.0**2 / values.mean(dtype=np.float64)))
                       for label, values in (("lumaPsnrDb", error), ("edgeLumaPsnrDb", error[edges]))}
        if phase == 0:
            Image.fromarray(np.rint(reconstruction[675:780,1220:1340]).astype(np.uint8)).save(args.output/f"{name}-crop.png")
    if phase == 0:
        original.crop((1220,675,1340,780)).save(args.output/"reference-crop.png")
    results.append(frame)
report = {"device":device.name(), "input":small, "output":full, "phases":[0,7,19,37],
          "method":"Uncompressed achromatic SDR scene, Lanczos reduction to 1080p, video-range 8-bit luma. Edges differ by >16 levels from their top or left neighbour.",
          "median":{mode:{metric:median(frame[mode][metric] for frame in results)
                          for metric in ("lumaPsnrDb", "edgeLumaPsnrDb")} for mode in ("linear", "metalFX")},
          "results":results}
(args.output/"quality.json").write_text(json.dumps(report, indent=2)+"\n")
print(json.dumps(report))
