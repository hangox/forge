import { createContext, useContext, useEffect, useMemo, useState, type ReactNode } from 'react'
import { formatNumber as formatNumberValue } from './format'

export const LOCALES = ['zh-CN', 'en-US'] as const
export type Locale = (typeof LOCALES)[number]
const STORAGE_KEY = 'forge.locale'

export function getInitialLocale(): Locale {
  if (typeof window === 'undefined') return 'zh-CN'
  const saved = window.localStorage.getItem(STORAGE_KEY)
  if (saved === 'zh-CN' || saved === 'en-US') return saved
  return window.navigator.language.toLowerCase().startsWith('en') ? 'en-US' : 'zh-CN'
}

type MessageValue = string | ((values: Record<string, string | number>) => string)
const messages = {
  'zh-CN': {
    language: '语言', chinese: '中文', english: 'English', copy: '复制', copyLink: '复制链接', copied: '已复制', copiedLink: '已复制链接', loading: '加载中…', retry: '重试', cancel: '取消', close: '关闭', confirm: '确认', save: '保存', delete: '删除', back: '返回', home: '首页',
    dashboard: '概览', jobs: '构建', runners: 'Runner', resources: '资源', relays: 'Relay', projects: '项目', workspaces: '工作区', reports: '报告', releases: '发布', releaseTokens: '发布凭据', webhooks: '告警通知', settings: '设置',
    mainNavigation: '主导航', pageNavigation: '页面', onlineSession: '在线会话', adminSession: 'admin 会话', readonlySession: 'readonly 会话', logout: '退出登录',
    // `manager <version> · <commit>` / `web <version> · <commit>` 这两行小字只有产品名本身，
    // 没有别的话可翻；这条是它的悬浮说明（也是给读屏用户的上下文），中英文各一句。
    // 2026-09-17 由 `managerVersionTitle` 改名——原来只讲 manager 一个容器，现在两行都在它
    // 下面，继续叫 "managerVersionTitle" 会跟内容对不上。
    buildVersionsTitle: '当前 manager 与 web 两个容器各自的版本号与构建 commit',
    systemOverview: '系统概览', activeBuilds: '活跃构建', recentBuilds: '最近构建', currentlyIdle: '当前空闲', viewLogs: '查看日志', status: '状态', time: '时间', projectCommand: '项目 / 命令', duration: '时长',
    noResults: '没有匹配的结果', noJobs: '没有匹配的构建', noRunners: '没有 runner', noWorkspaces: '还没有任何 workspace', noReports: '还没有任何客户端日志',
    notFound: '这个地址不存在。', returnHome: '回首页', invalidProjectLink: '这个地址不对——没有这个项目。', invalidRunnerLink: '这个地址不对——没有这台 runner。', invalidRelayLink: '这个地址不对，或者对应的 relay 已被移除。', backToProjects: '回 Projects 列表', backToRunners: '回 Runners 列表', backToRelays: '回 Relays 列表',
    errorLoading: '加载失败', rawDiagnostic: '原始诊断', retrying: '重试中…', loginPrompt: '贴入你的 token 进入调度中心', login: '登录', token: 'Token',
    apiError: ({ code }: Record<string, string | number>) => `请求失败（${code}）`, originalDiagnostic: ({ code, message }: Record<string, string | number>) => `原始诊断（${code}）：${message}`,
  },
  'en-US': {
    language: 'Language', chinese: 'Chinese', english: 'English', copy: 'Copy', copyLink: 'Copy link', copied: 'Copied', copiedLink: 'Link copied', loading: 'Loading…', retry: 'Retry', cancel: 'Cancel', close: 'Close', confirm: 'Confirm', save: 'Save', delete: 'Delete', back: 'Back', home: 'Home',
    dashboard: 'Dashboard', jobs: 'Jobs', runners: 'Runners', resources: 'Resources', relays: 'Relays', projects: 'Projects', workspaces: 'Workspaces', reports: 'Reports', releases: 'Releases', releaseTokens: 'Release Tokens', webhooks: 'Webhooks', settings: 'Settings',
    mainNavigation: 'Main navigation', pageNavigation: 'Pages', onlineSession: 'Online session', adminSession: 'admin session', readonlySession: 'readonly session', logout: 'Log out',
    buildVersionsTitle: 'Version and build commit of the running manager and web containers',
    systemOverview: 'System overview', activeBuilds: 'Active builds', recentBuilds: 'Recent builds', currentlyIdle: 'Currently idle', viewLogs: 'View logs', status: 'Status', time: 'Time', projectCommand: 'Project / command', duration: 'Duration',
    noResults: 'No matching results', noJobs: 'No matching builds', noRunners: 'No runners', noWorkspaces: 'No workspaces yet', noReports: 'No client reports yet',
    notFound: 'This address does not exist.', returnHome: 'Return home', invalidProjectLink: 'This address is invalid — the project does not exist.', invalidRunnerLink: 'This address is invalid — the runner does not exist.', invalidRelayLink: 'This address is invalid, or the relay has been removed.', backToProjects: 'Back to Projects', backToRunners: 'Back to Runners', backToRelays: 'Back to Relays',
    errorLoading: 'Failed to load', rawDiagnostic: 'Raw diagnostic', retrying: 'Retrying…', loginPrompt: 'Paste your token to enter the build control center', login: 'Log in', token: 'Token',
    apiError: ({ code }: Record<string, string | number>) => `Request failed (${code})`, originalDiagnostic: ({ code, message }: Record<string, string | number>) => `Raw diagnostic (${code}): ${message}`,
  },
} satisfies Record<Locale, Record<string, MessageValue>>

export type MessageKey = keyof typeof messages['zh-CN']
export type MessageValues = Record<string, string | number>
interface LocaleContextValue { locale: Locale; setLocale: (locale: Locale) => void; t: (key: MessageKey, values?: MessageValues) => string; formatDateTime: (value: number | Date) => string; formatNumber: (value: number) => string }
const LocaleContext = createContext<LocaleContextValue | null>(null)

export function runtimeLocale(): Locale { if (typeof document !== 'undefined' && document.documentElement.lang.toLowerCase().startsWith('en')) return 'en-US'; return 'zh-CN' }

export function LocaleProvider({ children }: { children: ReactNode }) {
  const [locale, setLocaleState] = useState<Locale>(getInitialLocale)
  const setLocale = (next: Locale) => { setLocaleState(next); window.localStorage.setItem(STORAGE_KEY, next) }
  useEffect(() => { document.documentElement.lang = locale }, [locale])
  const value = useMemo<LocaleContextValue>(() => ({ locale, setLocale, t: (key, values = {}) => { const value = messages[locale][key]; return typeof value === 'function' ? value(values) : value }, formatDateTime: value => new Intl.DateTimeFormat(locale, { dateStyle: 'medium', timeStyle: 'medium' }).format(value), formatNumber: value => formatNumberValue(value, locale) }), [locale])
  return <LocaleContext.Provider value={value}>{children}</LocaleContext.Provider>
}

export function useLocale(): LocaleContextValue { const context = useContext(LocaleContext); if (!context) throw new Error('useLocale must be used inside LocaleProvider'); return context }
export function LanguageSwitcher() { const { locale, setLocale, t } = useLocale(); return <label className="inline-flex items-center gap-2 text-xs text-zinc-500"><span>{t('language')}</span><select aria-label={t('language')} value={locale} onChange={event => setLocale(event.target.value as Locale)} className="rounded border border-zinc-200 bg-white px-2 py-1 text-xs text-zinc-700"><option value="zh-CN">{t('chinese')}</option><option value="en-US">{t('english')}</option></select></label> }
export function Localized({ zh, en }: { zh: ReactNode; en: ReactNode }) { const { locale } = useLocale(); return <>{locale === 'zh-CN' ? zh : en}</> }

const stableApiErrors: Record<string, { 'zh-CN': string; 'en-US': string }> = { BAD_TOKEN: { 'zh-CN': 'Token 无效或已过期。', 'en-US': 'The token is invalid or expired.' }, ROLE_FORBIDDEN: { 'zh-CN': '当前会话没有执行此操作的权限。', 'en-US': 'This session is not allowed to perform this operation.' }, NOT_FOUND: { 'zh-CN': '请求的资源不存在。', 'en-US': 'The requested resource does not exist.' }, JOB_NOT_FOUND: { 'zh-CN': '构建不存在或已被移除。', 'en-US': 'The build does not exist or was removed.' }, NO_RUNNER: { 'zh-CN': '当前没有可用的 runner。', 'en-US': 'No runner is currently available.' }, RUNNER_UNREACHABLE: { 'zh-CN': '无法连接到 runner，请稍后重试。', 'en-US': 'The runner is unreachable. Try again later.' }, REPORT_STORAGE_UNCONFIGURED: { 'zh-CN': 'manager 尚未配置客户端日志存储目录。', 'en-US': 'The manager has no client report storage directory configured.' }, REPORT_STORAGE_FULL: { 'zh-CN': '客户端日志存储空间已满。', 'en-US': 'Client report storage is full.' }, RELEASE_STORE_EMPTY: { 'zh-CN': '当前没有已发布的 CLI 版本。', 'en-US': 'There are no published CLI releases.' }, RELEASE_DOWNLOAD_BUSY: { 'zh-CN': '下载并发数已达上限，请稍后重试。', 'en-US': 'The download concurrency limit has been reached. Try again later.' }, INVALID_BODY: { 'zh-CN': '请求内容无效。', 'en-US': 'The request body is invalid.' }, INTERNAL: { 'zh-CN': 'manager 内部错误。', 'en-US': 'The manager encountered an internal error.' } }
export function localizedApiError(code: string, rawMessage: string, locale: Locale): string { const known = stableApiErrors[code]; return known ? known[locale] : locale === 'zh-CN' ? `原始诊断（${code}）：${rawMessage}` : `Raw diagnostic (${code}): ${rawMessage}` }
export function displayError(error: unknown, locale: Locale): string { if (error && typeof error === 'object' && 'code' in error && 'rawMessage' in error) { const apiError = error as { code: string; rawMessage: string }; return localizedApiError(apiError.code, apiError.rawMessage, locale) }; return error instanceof Error ? error.message : String(error) }
export { messages }
