"""Base Pi3X split into the two exported graphs, `dino` and `backbone`, image-only.

The reference pipeline and the export both build the model here, so they run the same math.
Three upstream helpers are replaced by shape-generic equivalents so one graph serves every
resolution rung: RoPE angles come from the positions directly instead of a cached table, patch
positions are not cached, and DINO's position embedding is resized to the patch grid by size.
The camera head's SVD orthogonalization has no ONNX op, so `backbone` returns the raw 3x3 and
the caller orthogonalizes it (`orthogonalize`).
"""

import torch
import torch.nn.functional as F
from torch import nn

from common import checkout, pi3x_weights

PATCH = 14


def _rope_forward(self, tokens, positions):
    half = tokens.size(3) // 2
    inv_freq = 1.0 / (self.base ** (torch.arange(0, half, 2, device=tokens.device).float() / half))

    def rope1d(part, pos):
        freqs = pos.float()[..., None] * inv_freq
        freqs = torch.cat((freqs, freqs), dim=-1)[:, None]
        cos, sin = freqs.cos().to(part.dtype), freqs.sin().to(part.dtype)
        first, second = part[..., : part.shape[-1] // 2], part[..., part.shape[-1] // 2:]
        return part * cos + torch.cat((-second, first), dim=-1) * sin

    y, x = tokens.chunk(2, dim=-1)
    return torch.cat((rope1d(y, positions[:, :, 0]), rope1d(x, positions[:, :, 1])), dim=-1)


def _positions(self, b, h, w, device):
    y = torch.arange(h, device=device)
    x = torch.arange(w, device=device)
    grid = torch.stack(torch.meshgrid(y, x, indexing="ij"), dim=-1).reshape(1, -1, 2)
    return grid.expand(b, -1, 2).clone()


def _interpolate_pos_encoding(self, x, w, h):
    previous = x.dtype
    pos_embed = self.pos_embed.float()
    n = pos_embed.shape[1] - 1
    m = int(n ** 0.5)
    dim = x.shape[-1]
    grid = pos_embed[:, 1:].reshape(1, m, m, dim).permute(0, 3, 1, 2)
    grid = F.interpolate(grid, size=(w // self.patch_size, h // self.patch_size), mode="bicubic",
                         align_corners=False)
    grid = grid.permute(0, 2, 3, 1).reshape(1, -1, dim)
    return torch.cat((pos_embed[:, :1], grid), dim=1).to(previous)


def _uv(width, height, aspect_ratio=None, dtype=None, device=None):
    # Every caller passes the grid's own aspect ratio, so it is recomputed from the grid.
    u = torch.arange(width, device=device).float()
    v = torch.arange(height, device=device).float()
    w = u.shape[0] * torch.ones((), device=device)
    h = v.shape[0] * torch.ones((), device=device)
    diagonal = torch.sqrt(w * w + h * h)
    u = (2 * u + 1 - w) / diagonal
    v = (2 * v + 1 - h) / diagonal
    u, v = torch.meshgrid(u, v, indexing="xy")
    return torch.stack([u, v], dim=-1).to(dtype)


def _with_uv(x):
    uv = _uv(x.shape[-1], x.shape[-2], dtype=x.dtype, device=x.device).permute(2, 0, 1)
    return torch.cat([x, uv.unsqueeze(0) + x[:, :2] * 0], dim=1)


def _conv_head_forward(self, hidden_states, image=None, patch_h=None, patch_w=None):
    # Upstream ConvHead.forward with the UV planes broadcast instead of expanded to a traced
    # batch size, and no activation checkpointing.
    x = self.projects(hidden_states).permute(0, 2, 1)
    x = x.reshape(x.shape[0], x.shape[1], patch_h, patch_w).contiguous()
    for block in self.upsample_blocks:
        if self.using_uv:
            x = _with_uv(x)
        for layer in block:
            x = layer(x)
    x = F.interpolate(x, (patch_h * PATCH, patch_w * PATCH), mode="bilinear", align_corners=False)
    if self.using_uv:
        x = _with_uv(x)
    if isinstance(self.output_block, nn.ModuleList):
        return [block(x) for block in self.output_block]
    return self.output_block(x)


def load(work, device="cpu", half=False):
    """Base Pi3X with the multimodal branches dropped and the shape-generic helpers in place."""
    checkout("pi3", work)
    import safetensors.torch
    from pi3.models import pi3x as pi3x_module
    from pi3.models.dinov2.models import vision_transformer
    from pi3.models.layers import conv_head, pos_embed

    pos_embed.RoPE2D.forward = _rope_forward
    pos_embed.PositionGetter.__call__ = _positions
    vision_transformer.DinoVisionTransformer.interpolate_pos_encoding = _interpolate_pos_encoding
    conv_head.ConvHead.forward = _conv_head_forward

    model = pi3x_module.Pi3X(use_multimodal=True)
    model.load_state_dict(safetensors.torch.load_file(str(pi3x_weights(work))), strict=True)
    model.disable_multimodal(free_cuda_cache=False)
    model = model.eval().requires_grad_(False)
    if half:
        model = model.half()
        for name in ("point_head", "conf_head", "camera_head", "metric_head"):
            getattr(model, name).float()
    return model.to(device)


class Dino(nn.Module):
    """`images [N,3,H,W]` in [0,1], H and W multiples of 14 -> `tokens [N,h,w,1024]` and
    `rgb_stats [N,h,w,6]`, the per-patch RGB mean and standard deviation."""

    def __init__(self, model):
        super().__init__()
        self.encoder = model.encoder
        self.register_buffer("mean", model.image_mean.float())
        self.register_buffer("std", model.image_std.float())

    def forward(self, images):
        h, w = images.shape[2] // PATCH, images.shape[3] // PATCH
        dtype = self.encoder.patch_embed.proj.weight.dtype
        normalized = ((images - self.mean) / self.std).to(dtype)
        tokens = self.encoder(normalized, is_training=True)["x_norm_patchtokens"]
        tokens = tokens.float().reshape(images.shape[0], h, w, -1)
        mean = F.avg_pool2d(images, PATCH)
        square = F.avg_pool2d(images * images, PATCH)
        std = torch.sqrt(torch.clamp(square - mean * mean, min=0.0))
        rgb = torch.cat([mean, std], dim=1).permute(0, 2, 3, 1)
        return tokens, rgb


class Backbone(nn.Module):
    """`tokens [N,h,w,1024]` of one chunk -> per view at patch centres: `point_tokens` and
    `conf_tokens [N,h,w,1024]`, `local_points [N,h,w,3]` (camera frame, before `metric`),
    `conf [N,h,w]` (logits), and `rotation [N,3,3]` (raw), `translation [N,3]`, `metric [1]`."""

    def __init__(self, model):
        super().__init__()
        self.model = model

    def forward(self, tokens):
        model = self.model
        n, h, w = tokens.shape[0], tokens.shape[1], tokens.shape[2]
        height, width = h * PATCH, w * PATCH
        dtype = model.register_token.dtype
        hidden = tokens.to(dtype).reshape(1, n, -1, tokens.shape[3])
        hidden, pos = model.decode(hidden, n, height, width, None, None)
        start = model.patch_start_idx
        ret_point = model.point_decoder(hidden, xpos=pos)
        ret_camera = model.camera_decoder(hidden, xpos=pos)
        pos_all = pos.reshape(1, -1, pos.shape[-1])
        ret_metric = model.metric_decoder(model.metric_token, hidden.reshape(1, -1, hidden.shape[-1]),
                                          xpos=pos_all[:, 0:1], ypos=pos_all)
        ret_conf = model.conf_decoder(hidden, xpos=pos)

        point_feat = ret_point[:, start:].float()
        xy, z = model.point_head(point_feat, patch_h=h, patch_w=w)
        z = torch.exp(z.clamp(max=15.0))
        local = torch.cat([xy * z, z], dim=1)[:, :, PATCH // 2::PATCH, PATCH // 2::PATCH]
        conf_feat = ret_conf[:, start:].float()
        conf = model.conf_head(conf_feat, patch_h=h, patch_w=w)[0]
        conf = conf[:, 0, PATCH // 2::PATCH, PATCH // 2::PATCH]

        camera = model.camera_head
        feat = ret_camera[:, start:].float()
        for block in camera.res_conv:
            feat = block(feat)
        feat = camera.avgpool(feat.permute(0, 2, 1).reshape(n, -1, h, w))
        feat = camera.more_mlps(feat.reshape(n, -1))
        rotation = camera.fc_rot(feat).reshape(n, 3, 3)
        translation = camera.fc_t(feat)
        metric = model.metric_head(ret_metric.float()).reshape(1).exp()
        return (ret_point[:, start:].float().reshape(n, h, w, -1),
                ret_conf[:, start:].float().reshape(n, h, w, -1),
                local.permute(0, 2, 3, 1), conf, rotation, translation, metric)


def orthogonalize(m):
    """Upstream `CameraHead.svd_orthogonalize` for `[N,3,3]` numpy arrays, in float64."""
    import numpy as np

    m = np.asarray(m, np.float64)
    m = m / np.maximum(np.linalg.norm(m, axis=-1, keepdims=True), 1e-12)
    t = np.swapaxes(m, -1, -2)
    u, _, vt = np.linalg.svd(t)
    v = np.swapaxes(vt, -1, -2)
    det = np.linalg.det(v @ np.swapaxes(u, -1, -2))
    v = np.concatenate([v[:, :, :-1], v[:, :, -1:] * det[:, None, None]], axis=2)
    return v @ np.swapaxes(u, -1, -2)
