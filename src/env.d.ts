/// <reference types="vite/client" />

/** 应用版本（vite.config.ts define 编译期注入） */
declare const __APP_VERSION__: string
/** PostHog API Key（vite.config.ts define 编译期注入，来自 .env） */
declare const VITE_POSTHOG_KEY: string
/** PostHog 上报域名（EdgeOne 代理，来自 .env） */
declare const VITE_POSTHOG_HOST: string
/** 开发模式下显式开启 PostHog 的开关（默认 'false'，仅设为 'true' 时允许开发模式上报） */
declare const VITE_ENABLE_POSTHOG: string

/** posthog-js 离线录屏扩展无内置 .d.ts，显式声明以支持静态副作用导入 */
declare module 'posthog-js/dist/posthog-recorder' {}
