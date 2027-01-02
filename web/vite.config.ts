/// <reference types="vite/client" />

import tailwindcss from '@tailwindcss/vite'
import vue from '@vitejs/plugin-vue'
import { defineConfig } from 'vite'

/**
 * Video.js 10 以 HTML 自定义元素方式接入（官方 Vue 指南）：
 * Vue 编译器默认把未知标签当组件解析并告警，这里显式声明。
 * 只列模板中真正用到的标签，避免误吞拼错的 Vue 组件。
 */
const videoJsElements = new Set(['video-player', 'video-neutral-skin', 'media-hotkey'])

// 开发期后端地址：默认本机，可用 ASMODAY_DEV_API 指向局域网真机（如 mi5x）
const API_TARGET = process.env.ASMODAY_DEV_API || 'http://127.0.0.1:4242'

// 前端产物输出到 web/dist（紧随前端工程，不再污染仓库根），供 rust-embed 打包进单二进制（见设计文档 2.3 / 9.1）
export default defineConfig({
  plugins: [
    vue({
      template: {
        compilerOptions: {
          isCustomElement: (tag) => videoJsElements.has(tag),
        },
      },
    }),
    tailwindcss(),
  ],
  /**
   * 子路径部署适配（设计文档 3.1）：base_url 由 config.toml 运行时决定，
   * 构建期无法写死。JS/CSS 内部的资源引用（含动态 import 与 modulepreload）
   * 一律改成相对所在文件的路径，配合 import.meta.url 在任意前缀下都能解析；
   * index.html 仍输出绝对 /assets/...，由后端 serve 时注入真实前缀。
   */
  experimental: {
    renderBuiltUrl(_filename, { hostType }) {
      return hostType === 'html' ? { relative: false } : { relative: true }
    },
  },
  build: {
    outDir: 'dist',
    emptyOutDir: true,
  },
  server: {
    port: 5173,
    // 开发期把 /api 代理到 Axum，避免跨域（ws: true 供终端 WebSocket 使用）
    proxy: {
      '/api': {
        target: API_TARGET,
        changeOrigin: true,
        ws: true,
        // 后端 CSRF 防线比 Host 与 Origin（src/api/auth.rs::origin_matches_host）。
        // changeOrigin 只改 Host，浏览器仍带 5173 的 Origin，Cookie 认证的写操作
        // 会被判跨站并回 403 E_FORBIDDEN（改密首当其冲）。只在 dev 代理里把
        // Origin/Referer 也改写成后端 host；生产构建不走 server.proxy，不受影响。
        configure: (proxy) => {
          proxy.on('proxyReq', (proxyReq) => {
            proxyReq.setHeader('origin', API_TARGET)
            proxyReq.setHeader('referer', `${API_TARGET}/`)
          })
        },
      },
    },
  },
})
