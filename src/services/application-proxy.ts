import {
  cancelProxyBridgeDownload,
  checkProxyBridgeUpdate,
  downloadProxyBridgeInstaller,
  getApplicationProxy,
  installProxyBridgePackage,
  listApplicationProxyApps,
  openProxyBridgeExtensionSettings,
  requestProxyBridgeExtensionApproval,
  setApplicationProxy,
} from './cmds'
import { mutate } from './mutate'

export const PROXYBRIDGE_PROJECT_URL =
  'https://github.com/InterceptSuite/ProxyBridge'
export const PROXYBRIDGE_RELEASES_URL =
  'https://github.com/InterceptSuite/ProxyBridge/releases'

export type ApplicationAction = 'proxy' | 'direct' | 'block'
export type ApplicationProtocol = 'both' | 'tcp' | 'udp'
export type ApplicationRouteMode = 'default' | 'rule' | 'globalNode' | 'ruleSet'

export type DependencyHealthStatus =
  | 'notInstalled'
  | 'ready'
  | 'incompatibleVersion'
  | 'invalidSignature'
  | 'extensionNeedsApproval'
  | 'runtimeError'

export type ExtensionAuthStatus =
  | 'unknown'
  | 'notApproved'
  | 'waitingForApproval'
  | 'waitingNetworkPermission'
  | 'authorized'
  | 'needsReboot'

export type CliLifecyclePhase =
  | 'stopped'
  | 'starting'
  | 'waitingExtensionApproval'
  | 'waitingNetworkPermission'
  | 'active'
  | 'needsReboot'
  | 'error'

export type DependencyTaskPhase =
  | 'idle'
  | 'checking'
  | 'downloading'
  | 'verifying'
  | 'awaitingInstallConfirm'
  | 'installing'
  | 'failed'
  | 'cancelled'

export type CompatibleReleaseInfo = {
  version: string
  tag: string
  assetName: string
  downloadUrl: string
  releaseUrl: string
  sizeBytes: number | null
  sha256: string | null
  publishedAt: string | null
}

export type VerifiedPackageInfo = {
  version: string
  assetName: string
  sha256: string
  expectedSha256: string | null
  signerAuthority: string
  teamId: string
  notarized: boolean
}

export type DependencySnapshot = {
  phase: DependencyTaskPhase
  downloadedBytes: number
  totalBytes: number | null
  progressPercent: number | null
  usedProxy: boolean | null
  availableRelease: CompatibleReleaseInfo | null
  verifiedPackage: VerifiedPackageInfo | null
  updateAvailable: boolean
  latestIncompatibleVersion: string | null
  lastCheckedAt: string | null
  error: string | null
  projectUrl: string
  licenseNotice: string
}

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
  status: DependencyHealthStatus
  compatible: boolean
  minCompatibleVersion: string
  maxCompatibleMajor: number
  signatureValid: boolean
  signatureTeamId: string | null
  signatureAuthority: string | null
  signatureError: string | null
  extensionStatus: ExtensionAuthStatus
  extensionDetail: string | null
  cliPhase: CliLifecyclePhase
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
    dependency: DependencySnapshot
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

export const checkProxyBridgeDependencyUpdate = async () =>
  (await checkProxyBridgeUpdate()) as DependencySnapshot

export const startProxyBridgeDownload = async (version?: string | null) =>
  (await downloadProxyBridgeInstaller(version ?? null)) as DependencySnapshot

export const cancelProxyBridgeDependencyDownload = async () =>
  (await cancelProxyBridgeDownload()) as DependencySnapshot

export const confirmInstallProxyBridge = async () =>
  (await installProxyBridgePackage()) as ApplicationView

export const requestProxyBridgeApproval = async () =>
  (await requestProxyBridgeExtensionApproval()) as ApplicationView

export const openMacosExtensionSettings = async () =>
  await openProxyBridgeExtensionSettings()
