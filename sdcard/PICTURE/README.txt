图片显示实验示例资源 (240x240, ST7789 LCD 分辨率)
=================================================

COLOR_BARS.BMP  : 24-bit 未压缩 BMP，彩条 + 灰阶 + RGB 渐变，用于校验解码/颜色
PANDORA.BMP     : 24-bit 未压缩 BMP，包含中英文、RGB565 彩条、灰阶渐变
PANDORA.JPG     : 基线 JPEG 240x240 (4:2:0, 质量 92)，用于 JPEG 解码显示

固件支持:
  - BMP: Windows 标准 24-bit 未压缩 BMP (BGR, 行按 4 字节对齐, 尺寸须为 240x240,
    支持正/负高度 bottom-up/top-down)，逐行流式读取，不占整帧缓冲。
  - JPEG: 基线顺序 JPEG (SOF0, 8-bit, Huffman)，1 或 3 分量，支持 4:4:4 / 4:2:2 /
    4:2:0 采样，尺寸须为 240x240，文件 <= 32 KB；不支持渐进式 (SOF2) 和非零
    restart interval。解码工作内存复用未使用的 SRAM2 (0x10000000)，逐 MCU 行
    输出 RGB565，主机端已与 PIL 解码结果比对验证。
  - 生成脚本: scripts/gen_pictures.py
