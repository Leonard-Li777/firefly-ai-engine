import { defineConfig, loadEnv } from 'vite'
import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'
import { cssLogicalRtlPlugin } from './scripts/vite-plugin-css-logical-rtl.mjs'
import fs from 'fs'
import path from 'path'

export default defineConfig(({ mode }) => {
  // 优先加载当前仓库 .env；若作为 monorepo 子模块运行且当前目录无 .env，
  // 仅在确认上级确为 monorepo 根（存在 pnpm-workspace.yaml 与 .env）时回退读取，
  // 避免独立开源克隆场景误读宿主磁盘上层的无关 .env。
  // CI 场景下通过 process.env 传入的 VITE_POSTHOG_* 优先级最高。
  const monorepoRoot = path.resolve(__dirname, '../../')
  const envFileNames = ['.env', '.env.local', `.env.${mode}`, `.env.${mode}.local`]
  const hasEnvInDir = (dir: string) => envFileNames.some(f => fs.existsSync(path.resolve(dir, f)))
  const hasLocalEnv = hasEnvInDir(__dirname)
  const hasMonorepoEnv =
    !hasLocalEnv &&
    fs.existsSync(path.resolve(monorepoRoot, 'pnpm-workspace.yaml')) &&
    hasEnvInDir(monorepoRoot)
  const envDir = hasMonorepoEnv ? monorepoRoot : __dirname
  const env = loadEnv(mode, envDir, '')
  return {
    plugins: [react(), tailwindcss(), cssLogicalRtlPlugin()],
    define: {
      __APP_VERSION__: JSON.stringify(process.env.npm_package_version || '0.1.0'),
      VITE_POSTHOG_KEY: JSON.stringify(
        process.env.VITE_POSTHOG_KEY || env.VITE_POSTHOG_KEY || ''
      ),
      VITE_POSTHOG_HOST: JSON.stringify(
        process.env.VITE_POSTHOG_HOST || env.VITE_POSTHOG_HOST || 'https://aifolder-analysis.iocn.cn'
      ),
      VITE_ENABLE_POSTHOG: JSON.stringify(
        process.env.VITE_ENABLE_POSTHOG ||
          process.env.ENABLE_POSTHOG ||
          env.VITE_ENABLE_POSTHOG ||
          env.ENABLE_POSTHOG ||
          'false'
      )
    },
    resolve: {
      alias: {
        '@': path.resolve(__dirname, './src')
      }
    },
    server: {
      port: 38410,
      strictPort: false
    }
  }
})
