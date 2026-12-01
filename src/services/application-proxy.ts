import {
  getApplicationProxy,
  listApplicationProxyApps,
  setApplicationProxy,
} from './cmds'
import { mutate } from './mutate'

export const PROXYBRIDGE_RELEASES_URL =
  'https://github.com/InterceptSuite/ProxyBridge/releases'

export type ApplicationAction = 'proxy' | 'direct' | 'block'
export type ApplicationProtocol = 'both' | 'tcp' | 'udp'
export type ApplicationRouteMode = 'default' | 'rule' | 'globalNode' | 'ruleSet'

export type CustomRuleSet = {
  id: string
  name: string
  rules: string[]
}

export type ApplicationRule = {
  id: number
  name: string
  pattern: string
  targetHosts: string
  targetPorts: string
  protocol: ApplicationProtocol
  action: ApplicationAction
  routeMode: ApplicationRouteMode
  routeTarget: string
  enabled: boolean
}

export type ApplicationSettings = {
  enabled: boolean
  sendDomainToProxy: boolean
  rules: ApplicationRule[]
  ruleSets: CustomRuleSet[]
}

export type ProxyBridgeInstallStatus = {
  installed: boolean
  binaryPath: string | null
  version: string | null
  guiRunning: boolean
  downloadUrl: string
}

export type RoutingOptions = {
  groups: string[]
  nodes: string[]
}

export type ApplicationView = {
  settings: ApplicationSettings
  stats: {
    running: boolean
    proxybridge: ProxyBridgeInstallStatus
    tunConflict: boolean
    systemProxy: boolean
    endpointReady: boolean
    secondaryCoreRunning: boolean
    secondaryCoreListeners: number
    error: string | null
    recentLogs: string[]
  }
  routingOptions: RoutingOptions
}

export type InstalledApp = {
  name: string
  bundleId: string
  path: string
}

export const readApplicationProxy = async () =>
  (await getApplicationProxy()) as ApplicationView | null

export const saveApplicationProxy = (settings: ApplicationSettings) =>
  mutate(async () => (await setApplicationProxy(settings)) as ApplicationView, {
    id: 'application-proxy',
  })

export const listInstalledApps = async () =>
  (await listApplicationProxyApps()) as InstalledApp[]
