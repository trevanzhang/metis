# Metis G5 图标

默认使用银白陶瓷底、黑曜石狐狸。深色版为石墨底、银白狐狸，供手动选用。现有程序仍使用默认资源，不会自动跟随系统切换。查看 [preview.png](preview.png) 时设为 100% 可检查实际像素大小。

| 用途 | 浅色默认 / 浅背景 | 深色备选 / 深背景 |
| --- | --- | --- |
| Windows 应用 | metis.ico | metis-dark.ico |
| 应用 PNG | metis-icon-{N}.png | metis-icon-dark-{N}.png |
| 应用矢量简版 | metis-app-icon.svg | metis-app-icon-dark.svg |
| 网站透明标识 | metis-mark.svg | metis-mark-dark.svg |
| 网站透明 PNG | metis-mark-512.png | metis-mark-dark-512.png |
| 网站标签页 | favicon.svg、favicon.ico、favicon-{N}.png | favicon-dark.svg、favicon-dark.ico、favicon-dark-{N}.png |
| 透明单色托盘 | metis-tray-light.svg、metis-tray-light-32.png | metis-tray-dark.svg、metis-tray-dark-32.png |

## 桌面端

- 现有 build.rs、metis.rc 使用 metis.ico，UI 使用 metis-icon-512.png，Windows 托盘使用 metis-tray-32.png。托盘默认固定使用带浅色底板的 32px 图标，便于在两种背景上识别。单色托盘的 light / dark 沿用背景色命名。
- 应用 ICO 内含 16、20、24、32、40、48、64、96、128、192、256px。独立 PNG 另有 180、512、1024px。托盘与 48px 及以下位图采用 micro 光学校正版，眼鼻加大、鼻尖间隙拉开。64px 起采用 front 原始比例。16px 仍会损失部分颊尖和眼形细节。
- 应用 PNG 与 ICO 来自 MetisFoxG5 v004 的 Blender 正交渲染，仅保留圆角底板内画面，外角透明。应用 SVG 是同轮廓的矢量简版，不含棚拍阴影。优先用 PNG 展示材质。

## 网站

网站标识为独立的四条闭合 Bézier 轮廓，背景透明。根据标识实际所在区域的底色选择对应文件。在导航栏等小尺寸场景也可用单色托盘 SVG。favicon PNG 提供 16、32、48px，ICO 另含 24px。下面示例假设网站将本目录映射为 /branding/，部署时按实际路径调整。

~~~html
<link rel="icon" href="/branding/favicon.ico" sizes="any">
<link rel="icon" href="/branding/favicon.svg" type="image/svg+xml">
<link rel="icon" href="/branding/favicon-dark.svg" type="image/svg+xml" media="(prefers-color-scheme: dark)">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="/branding/metis-mark-dark.svg">
  <img src="/branding/metis-mark.svg" alt="Metis" width="96" height="96">
</picture>
~~~

仅在页面主题跟随系统时使用该媒体查询。手动切换主题的页面应按页面状态选图。
