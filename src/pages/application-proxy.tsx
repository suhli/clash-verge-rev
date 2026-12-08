import {
  AddRounded,
  AppsRounded,
  ArrowDownwardRounded,
  ArrowUpwardRounded,
  CheckCircleOutlineRounded,
  CloseRounded,
  ContentCopyRounded,
  DeleteOutlineRounded,
  DownloadRounded,
  EditOutlined,
  ExpandMoreRounded,
  OpenInNewRounded,
  RefreshRounded,
  RuleFolderOutlined,
  SettingsRounded,
  SystemUpdateAltRounded,
  VerifiedUserOutlined,
} from '@mui/icons-material'
import {
  Accordion,
  AccordionDetails,
  AccordionSummary,
  Alert,
  AlertTitle,
  Autocomplete,
  Box,
  Button,
  Chip,
  Dialog,
  DialogActions,
  DialogContent,
  DialogTitle,
  Divider,
  FormControl,
  IconButton,
  InputLabel,
  LinearProgress,
  Link,
  List,
  ListItemButton,
  ListItemText,
  MenuItem,
  Paper,
  Select,
  Stack,
  Switch,
  TextField,
  Tooltip,
  Typography,
} from '@mui/material'
import { writeText } from '@tauri-apps/plugin-clipboard-manager'
import { useCallback, useMemo, useState } from 'react'
import { useTranslation } from 'react-i18next'
import useSWR from 'swr'

import { BaseEmpty, BasePage } from '@/components/base'
import {
  cancelProxyBridgeDependencyDownload,
  checkProxyBridgeDependencyUpdate,
  confirmInstallProxyBridge,
  listInstalledApps,
  openMacosExtensionSettings,
  PROXYBRIDGE_PROJECT_URL,
  PROXYBRIDGE_RELEASES_URL,
  readApplicationProxy,
  requestProxyBridgeApproval,
  saveApplicationProxy,
  startProxyBridgeDownload,
  type ApplicationAction,
  type ApplicationProtocol,
  type ApplicationRouteMode,
  type ApplicationRule,
  type ApplicationSettings,
  type CustomRuleSet,
  type DependencyTaskPhase,
  type ExtensionAuthStatus,
  type InstalledApp,
} from '@/services/application-proxy'
import { showNotice } from '@/services/notice-service'
import { openExternalUrl } from '@/utils/open-external-url'

const BREW_INSTALL_CMD = 'brew install --cask proxybridge'

const defaultRuleDraft = (): ApplicationRule => ({
  id: 0,
  name: '',
  pattern: '',
  targetHosts: '*',
  targetPorts: '*',
  protocol: 'both',
  action: 'proxy',
  routeMode: 'default',
  routeTarget: '',
  enabled: true,
})

type RuleSetDraft = {
  originalId: string | null
  id: string
  name: string
  rulesText: string
}

const emptyRuleSetDraft = (): RuleSetDraft => ({
  originalId: null,
  id: '',
  name: '',
  rulesText:
    '# Example:\nDOMAIN-SUFFIX,openai.com,Proxy\nGEOIP,CN,DIRECT\nMATCH,Proxy',
})

const slugifyRuleSetId = (name: string, existingIds: Set<string>) => {
  const base =
    name
      .trim()
      .toLowerCase()
      .replace(/[^a-z0-9_-]+/g, '_')
      .replace(/^_+|_+$/g, '')
      .slice(0, 48) || 'ruleset'
  let candidate = base
  let suffix = 2
  while (existingIds.has(candidate)) {
    candidate = `${base}_${suffix}`
    suffix += 1
  }
  return candidate
}

const formatBytes = (bytes: number): string => {
  if (bytes < 1024) return `${bytes} B`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`
}

const isBusyDependencyPhase = (phase?: DependencyTaskPhase): boolean =>
  phase === 'checking' ||
  phase === 'downloading' ||
  phase === 'verifying' ||
  phase === 'installing'

const ApplicationProxyPage = () => {
  const { t } = useTranslation()
  const { data, mutate, isLoading } = useSWR(
    'application-proxy',
    readApplicationProxy,
    {
      refreshInterval: (latest) => {
        const phase = latest?.stats.dependency.phase
        const ext = latest?.stats.proxybridge.extensionStatus
        const cli = latest?.stats.proxybridge.cliPhase
        return isBusyDependencyPhase(phase) ||
          ext === 'waitingForApproval' ||
          ext === 'waitingNetworkPermission' ||
          cli === 'starting'
          ? 500
          : 2000
      },
    },
  )

  const [saving, setSaving] = useState(false)
  const [depActionPending, setDepActionPending] = useState(false)
  const [enableAfterSetup, setEnableAfterSetup] = useState(false)
  const [firstEnableDialogOpen, setFirstEnableDialogOpen] = useState(false)

  const [ruleDialogOpen, setRuleDialogOpen] = useState(false)
  const [editingRuleIndex, setEditingRuleIndex] = useState<number | null>(null)
  const [ruleDraft, setRuleDraft] = useState<ApplicationRule>(defaultRuleDraft)

  const [pickerOpen, setPickerOpen] = useState(false)
  const [pickerSearch, setPickerSearch] = useState('')
  const [installedApps, setInstalledApps] = useState<InstalledApp[]>([])
  const [loadingApps, setLoadingApps] = useState(false)

  const [ruleSetDialogOpen, setRuleSetDialogOpen] = useState(false)
  const [ruleSetDraft, setRuleSetDraft] =
    useState<RuleSetDraft>(emptyRuleSetDraft)

  const settings = data?.settings
  const stats = data?.stats
  const routingOptions = data?.routingOptions
  const pb = stats?.proxybridge
  const dep = stats?.dependency

  const proxyTargetOptions = useMemo(() => {
    const groups = routingOptions?.groups ?? []
    const nodes = routingOptions?.nodes ?? []
    return [...groups, ...nodes.filter((name) => !groups.includes(name))]
  }, [routingOptions])

  const ruleSetNameById = useMemo(() => {
    const map = new Map<string, string>()
    for (const set of settings?.ruleSets ?? []) {
      map.set(set.id, set.name)
    }
    return map
  }, [settings?.ruleSets])

  const persist = useCallback(
    async (next: ApplicationSettings) => {
      setSaving(true)
      try {
        const result = await saveApplicationProxy(next)
        if (result.ok) {
          await mutate(result.value, { revalidate: false })
        }
      } finally {
        setSaving(false)
      }
    },
    [mutate],
  )

  const handleOpenExternal = useCallback(async (url: string) => {
    try {
      await openExternalUrl(url)
    } catch (error) {
      showNotice.error(error instanceof Error ? error.message : String(error))
    }
  }, [])

  const handleCopyBrew = useCallback(async () => {
    try {
      await writeText(BREW_INSTALL_CMD)
      showNotice.success(t('layout.applicationProxy.install.copiedBrew'))
    } catch (error) {
      showNotice.error(error instanceof Error ? error.message : String(error))
    }
  }, [t])

  const handleRefresh = useCallback(() => {
    void mutate()
  }, [mutate])

  const handleCheckUpdate = useCallback(async () => {
    setDepActionPending(true)
    try {
      const next = await checkProxyBridgeDependencyUpdate()
      await mutate()
      if (next.error) {
        showNotice.error(next.error)
      } else if (!next.updateAvailable && pb?.installed) {
        showNotice.info(t('layout.applicationProxy.dependency.upToDate'))
      }
    } catch (error) {
      showNotice.error(error instanceof Error ? error.message : String(error))
    } finally {
      setDepActionPending(false)
    }
  }, [mutate, pb?.installed, t])

  const handleStartDownload = useCallback(
    async (version?: string | null) => {
      setDepActionPending(true)
      try {
        await startProxyBridgeDownload(version)
        await mutate()
      } catch (error) {
        showNotice.error(error instanceof Error ? error.message : String(error))
      } finally {
        setDepActionPending(false)
      }
    },
    [mutate],
  )

  const handleCancelDownload = useCallback(async () => {
    setDepActionPending(true)
    setEnableAfterSetup(false)
    try {
      await cancelProxyBridgeDependencyDownload()
      await mutate()
    } catch (error) {
      showNotice.error(error instanceof Error ? error.message : String(error))
    } finally {
      setDepActionPending(false)
    }
  }, [mutate])

  const handleConfirmInstall = useCallback(async () => {
    setDepActionPending(true)
    try {
      const nextView = await confirmInstallProxyBridge()
      await mutate(nextView, { revalidate: false })
      if (nextView.stats.proxybridge.installed) {
        showNotice.success(
          t('layout.applicationProxy.dependency.installSuccess'),
        )
      }
      if (
        enableAfterSetup &&
        nextView.stats.proxybridge.installed &&
        nextView.stats.proxybridge.compatible &&
        nextView.stats.proxybridge.signatureValid &&
        !nextView.stats.tunConflict &&
        !nextView.settings.enabled
      ) {
        setEnableAfterSetup(false)
        await persist({ ...nextView.settings, enabled: true })
      }
    } catch (error) {
      showNotice.error(error instanceof Error ? error.message : String(error))
      await mutate()
    } finally {
      setDepActionPending(false)
    }
  }, [enableAfterSetup, mutate, persist, t])

  const handleRequestApproval = useCallback(async () => {
    setDepActionPending(true)
    try {
      const nextView = await requestProxyBridgeApproval()
      await mutate(nextView, { revalidate: false })
    } catch (error) {
      showNotice.error(error instanceof Error ? error.message : String(error))
      await mutate()
    } finally {
      setDepActionPending(false)
    }
  }, [mutate])

  const handleOpenExtensionSettings = useCallback(async () => {
    try {
      await openMacosExtensionSettings()
    } catch (error) {
      showNotice.error(error instanceof Error ? error.message : String(error))
    }
  }, [])

  const handleToggleEnable = useCallback(
    (checked: boolean) => {
      if (!settings) return
      if (
        checked &&
        pb &&
        (!pb.installed || !pb.compatible || !pb.signatureValid)
      ) {
        setFirstEnableDialogOpen(true)
        return
      }
      void persist({ ...settings, enabled: checked })
    },
    [pb, persist, settings],
  )

  const handleConfirmFirstEnable = useCallback(() => {
    setFirstEnableDialogOpen(false)
    setEnableAfterSetup(true)
    void handleStartDownload()
  }, [handleStartDownload])

  const openAppPicker = useCallback(async () => {
    setPickerOpen(true)
    setPickerSearch('')
    setLoadingApps(true)
    try {
      const list = await listInstalledApps()
      setInstalledApps(list)
    } catch (error) {
      showNotice.error(error instanceof Error ? error.message : String(error))
    } finally {
      setLoadingApps(false)
    }
  }, [])

  const filteredApps = useMemo(() => {
    const query = pickerSearch.trim().toLowerCase()
    if (!query) return installedApps
    return installedApps.filter(
      (app) =>
        app.name.toLowerCase().includes(query) ||
        app.bundleId.toLowerCase().includes(query),
    )
  }, [installedApps, pickerSearch])

  const openNewRuleDialog = useCallback((app?: InstalledApp) => {
    setEditingRuleIndex(null)
    setRuleDraft({
      ...defaultRuleDraft(),
      name: app?.name ?? '',
      pattern: app?.bundleId ?? '',
    })
    setRuleDialogOpen(true)
  }, [])

  const openEditRuleDialog = useCallback(
    (index: number) => {
      if (!settings) return
      const target = settings.rules[index]
      if (!target) return
      setEditingRuleIndex(index)
      setRuleDraft({ ...target })
      setRuleDialogOpen(true)
    },
    [settings],
  )

  const handleSaveRuleDraft = useCallback(async () => {
    if (!settings) return
    const nextRules = [...settings.rules]
    if (editingRuleIndex === null) {
      nextRules.push(ruleDraft)
    } else {
      nextRules[editingRuleIndex] = ruleDraft
    }
    setRuleDialogOpen(false)
    await persist({ ...settings, rules: nextRules })
  }, [editingRuleIndex, persist, ruleDraft, settings])

  const handleToggleRule = useCallback(
    async (index: number, enabled: boolean) => {
      if (!settings) return
      const nextRules = settings.rules.map((item, idx) =>
        idx === index ? { ...item, enabled } : item,
      )
      await persist({ ...settings, rules: nextRules })
    },
    [persist, settings],
  )

  const handleDeleteRule = useCallback(
    async (index: number) => {
      if (!settings) return
      const nextRules = settings.rules.filter((_, idx) => idx !== index)
      await persist({ ...settings, rules: nextRules })
    },
    [persist, settings],
  )

  const handleMoveRule = useCallback(
    async (index: number, delta: -1 | 1) => {
      if (!settings) return
      const target = index + delta
      if (target < 0 || target >= settings.rules.length) return
      const nextRules = [...settings.rules]
      const [moved] = nextRules.splice(index, 1)
      nextRules.splice(target, 0, moved)
      await persist({ ...settings, rules: nextRules })
    },
    [persist, settings],
  )

  const openNewRuleSetDialog = useCallback(() => {
    setRuleSetDraft(emptyRuleSetDraft())
    setRuleSetDialogOpen(true)
  }, [])

  const openEditRuleSetDialog = useCallback((set: CustomRuleSet) => {
    setRuleSetDraft({
      originalId: set.id,
      id: set.id,
      name: set.name,
      rulesText: set.rules.join('\n'),
    })
    setRuleSetDialogOpen(true)
  }, [])

  const handleSaveRuleSet = useCallback(async () => {
    if (!settings) return
    const trimmedName = ruleSetDraft.name.trim()
    if (!trimmedName) {
      showNotice.error(t('layout.applicationProxy.ruleSets.nameRequired'))
      return
    }
    const rules = ruleSetDraft.rulesText
      .split('\n')
      .map((line) => line.trim())
      .filter((line) => line.length > 0 && !line.startsWith('#'))

    const existingIds = new Set(
      settings.ruleSets
        .filter((item) => item.id !== ruleSetDraft.originalId)
        .map((item) => item.id),
    )
    const id =
      ruleSetDraft.originalId ?? slugifyRuleSetId(trimmedName, existingIds)
    const entry: CustomRuleSet = { id, name: trimmedName, rules }

    const nextRuleSets =
      ruleSetDraft.originalId === null
        ? [...settings.ruleSets, entry]
        : settings.ruleSets.map((item) =>
            item.id === ruleSetDraft.originalId ? entry : item,
          )
    setRuleSetDialogOpen(false)
    await persist({ ...settings, ruleSets: nextRuleSets })
  }, [persist, ruleSetDraft, settings, t])

  const handleDeleteRuleSet = useCallback(
    async (id: string) => {
      if (!settings) return
      const inUse = settings.rules.some(
        (rule) =>
          rule.action === 'proxy' &&
          rule.routeMode === 'ruleSet' &&
          rule.routeTarget === id,
      )
      if (inUse) {
        showNotice.error(t('layout.applicationProxy.ruleSets.inUseError'))
        return
      }
      const nextRuleSets = settings.ruleSets.filter((item) => item.id !== id)
      await persist({ ...settings, ruleSets: nextRuleSets })
    },
    [persist, settings, t],
  )

  const formatRouteLabel = useCallback(
    (rule: ApplicationRule) => {
      if (rule.action === 'direct') {
        return t('layout.applicationProxy.actions.direct')
      }
      if (rule.action === 'block') {
        return t('layout.applicationProxy.actions.block')
      }
      switch (rule.routeMode) {
        case 'default':
          return t('layout.applicationProxy.routeModes.default')
        case 'rule':
          return t('layout.applicationProxy.routeModes.rule')
        case 'globalNode':
          return `${t('layout.applicationProxy.routeModes.globalNode')}: ${rule.routeTarget || '-'}`
        case 'ruleSet': {
          const setName =
            ruleSetNameById.get(rule.routeTarget) ?? rule.routeTarget
          return `${t('layout.applicationProxy.routeModes.ruleSet')}: ${setName || '-'}`
        }
      }
    },
    [ruleSetNameById, t],
  )

  const routeChipColor = (
    rule: ApplicationRule,
  ): 'primary' | 'secondary' | 'success' | 'error' | 'warning' | 'default' => {
    if (rule.action === 'direct') return 'success'
    if (rule.action === 'block') return 'error'
    switch (rule.routeMode) {
      case 'default':
        return 'default'
      case 'rule':
        return 'primary'
      case 'globalNode':
        return 'warning'
      case 'ruleSet':
        return 'secondary'
    }
  }

  const formatExtensionStatus = useCallback(
    (status?: ExtensionAuthStatus) => {
      switch (status) {
        case 'authorized':
          return t('layout.applicationProxy.extension.statusAuthorized')
        case 'waitingForApproval':
        case 'waitingNetworkPermission':
          return t('layout.applicationProxy.extension.statusWaiting')
        case 'notApproved':
          return t('layout.applicationProxy.extension.statusNotApproved')
        case 'needsReboot':
          return t('layout.applicationProxy.extension.statusNeedsReboot')
        default:
          return t('layout.applicationProxy.extension.statusUnknown')
      }
    },
    [t],
  )

  const dependencyBusy = depActionPending || isBusyDependencyPhase(dep?.phase)
  const needsSetupBanner =
    pb !== undefined && (!pb.installed || !pb.compatible || !pb.signatureValid)
  const needsExtensionBanner =
    pb !== undefined &&
    pb.installed &&
    pb.compatible &&
    pb.signatureValid &&
    !pb.guiRunning &&
    (pb.extensionStatus === 'notApproved' ||
      pb.extensionStatus === 'waitingForApproval' ||
      pb.extensionStatus === 'waitingNetworkPermission' ||
      pb.extensionStatus === 'needsReboot')

  const statusChip = useMemo(() => {
    if (stats?.running) {
      return {
        color: 'success' as const,
        label: t('layout.applicationProxy.status.running'),
      }
    }
    if (
      pb?.extensionStatus === 'waitingForApproval' ||
      pb?.extensionStatus === 'waitingNetworkPermission'
    ) {
      return {
        color: 'warning' as const,
        label: t('layout.applicationProxy.status.waitingApproval'),
      }
    }
    if (pb?.cliPhase === 'starting') {
      return {
        color: 'info' as const,
        label: t('layout.applicationProxy.status.starting'),
      }
    }
    return {
      color: 'default' as const,
      label: t('layout.applicationProxy.status.stopped'),
    }
  }, [pb?.cliPhase, pb?.extensionStatus, stats?.running, t])

  const verifiedPkg = dep?.verifiedPackage
  const confirmInstallOpen =
    dep?.phase === 'awaitingInstallConfirm' && Boolean(verifiedPkg)

  return (
    <BasePage
      title={t('layout.applicationProxy.title')}
      header={
        <Stack direction="row" spacing={1} sx={{ alignItems: 'center' }}>
          {dep?.updateAvailable && dep.availableRelease && !dependencyBusy && (
            <Button
              size="small"
              variant="outlined"
              color="primary"
              startIcon={<SystemUpdateAltRounded />}
              onClick={() =>
                void handleStartDownload(dep.availableRelease?.version)
              }
            >
              {t('layout.applicationProxy.dependency.updateTo', {
                version: dep.availableRelease.version,
              })}
            </Button>
          )}
          <Tooltip title={t('layout.applicationProxy.refresh')}>
            <IconButton size="small" onClick={handleRefresh}>
              <RefreshRounded fontSize="small" />
            </IconButton>
          </Tooltip>
        </Stack>
      }
    >
      {!data && !isLoading ? (
        <BaseEmpty text={t('layout.applicationProxy.unavailable')} />
      ) : (
        <Stack spacing={2} sx={{ pb: 2 }}>
          {/* Guided Dependency Setup Banner (hidden once installed, compatible, and verified) */}
          {needsSetupBanner && pb && (
            <Alert
              severity={
                pb.installed && !pb.signatureValid ? 'error' : 'warning'
              }
              action={
                <Stack
                  direction="row"
                  spacing={1}
                  sx={{ alignItems: 'center' }}
                >
                  <Button
                    color="inherit"
                    size="small"
                    variant="outlined"
                    disabled={dependencyBusy}
                    startIcon={<DownloadRounded />}
                    onClick={() => void handleStartDownload()}
                  >
                    {!pb.installed
                      ? t('layout.applicationProxy.install.downloadButton')
                      : !pb.signatureValid
                        ? t('layout.applicationProxy.install.reinstallButton')
                        : t(
                            'layout.applicationProxy.install.downloadCompatibleButton',
                          )}
                  </Button>
                  <Button
                    color="inherit"
                    size="small"
                    disabled={dependencyBusy}
                    startIcon={<RefreshRounded />}
                    onClick={handleRefresh}
                  >
                    {t('layout.applicationProxy.install.recheck')}
                  </Button>
                </Stack>
              }
            >
              <AlertTitle>
                {!pb.installed
                  ? t('layout.applicationProxy.install.missingTitle')
                  : !pb.signatureValid
                    ? t('layout.applicationProxy.install.invalidSignatureTitle')
                    : t('layout.applicationProxy.install.incompatibleTitle')}
              </AlertTitle>
              <Typography variant="body2" sx={{ mb: 1 }}>
                {!pb.installed
                  ? t('layout.applicationProxy.install.missingDescription')
                  : !pb.signatureValid
                    ? pb.signatureError ||
                      t(
                        'layout.applicationProxy.install.invalidSignatureDescription',
                        { team: 'L4HJT32Z59' },
                      )
                    : t(
                        'layout.applicationProxy.install.incompatibleDescription',
                        {
                          installed: pb.version || 'unknown',
                          min: pb.minCompatibleVersion,
                          max: pb.maxCompatibleMajor,
                        },
                      )}
              </Typography>
              <Stack
                direction="row"
                spacing={1}
                sx={{ alignItems: 'center', flexWrap: 'wrap' }}
              >
                <Typography variant="caption" color="text.secondary">
                  {t('layout.applicationProxy.install.manualFallback')}
                </Typography>
                <Link
                  component="button"
                  variant="caption"
                  underline="hover"
                  onClick={() =>
                    void handleOpenExternal(
                      pb.downloadUrl || PROXYBRIDGE_RELEASES_URL,
                    )
                  }
                >
                  {t('layout.applicationProxy.install.githubButton')}
                </Link>
                <Typography
                  variant="caption"
                  sx={{
                    fontFamily: 'monospace',
                    px: 1,
                    py: 0.25,
                    borderRadius: 1,
                    bgcolor: 'action.hover',
                  }}
                >
                  {BREW_INSTALL_CMD}
                </Typography>
                <Tooltip title={t('layout.applicationProxy.install.copyBrew')}>
                  <IconButton size="small" onClick={handleCopyBrew}>
                    <ContentCopyRounded fontSize="inherit" />
                  </IconButton>
                </Tooltip>
              </Stack>
            </Alert>
          )}

          {/* Active Download / Verify / Install Progress */}
          {dep &&
            (dep.phase === 'checking' ||
              dep.phase === 'downloading' ||
              dep.phase === 'verifying' ||
              dep.phase === 'installing') && (
              <Paper variant="outlined" sx={{ p: 2, borderRadius: 2 }}>
                <Stack spacing={1.25}>
                  <Stack
                    direction="row"
                    spacing={1}
                    sx={{
                      justifyContent: 'space-between',
                      alignItems: 'center',
                    }}
                  >
                    <Stack
                      direction="row"
                      spacing={1}
                      sx={{ alignItems: 'center', flexWrap: 'wrap' }}
                    >
                      <Typography variant="body2" sx={{ fontWeight: 600 }}>
                        {dep.phase === 'checking' &&
                          t('layout.applicationProxy.dependency.checking')}
                        {dep.phase === 'downloading' &&
                          t('layout.applicationProxy.dependency.downloading', {
                            version: dep.availableRelease?.version ?? '',
                          })}
                        {dep.phase === 'verifying' &&
                          t('layout.applicationProxy.dependency.verifying')}
                        {dep.phase === 'installing' &&
                          t('layout.applicationProxy.dependency.installing')}
                      </Typography>
                      {dep.phase === 'downloading' &&
                        dep.usedProxy !== null && (
                          <Chip
                            size="small"
                            variant="outlined"
                            label={
                              dep.usedProxy
                                ? t(
                                    'layout.applicationProxy.dependency.viaProxy',
                                  )
                                : t('layout.applicationProxy.dependency.direct')
                            }
                          />
                        )}
                    </Stack>
                    {dep.phase !== 'installing' && (
                      <Button
                        size="small"
                        color="inherit"
                        startIcon={<CloseRounded />}
                        onClick={() => void handleCancelDownload()}
                      >
                        {t('layout.applicationProxy.dependency.cancel')}
                      </Button>
                    )}
                  </Stack>
                  <LinearProgress
                    variant={
                      dep.phase === 'downloading' &&
                      dep.progressPercent !== null
                        ? 'determinate'
                        : 'indeterminate'
                    }
                    value={dep.progressPercent ?? undefined}
                  />
                  {dep.phase === 'downloading' && (
                    <Typography variant="caption" color="text.secondary">
                      {dep.totalBytes
                        ? `${formatBytes(dep.downloadedBytes)} / ${formatBytes(dep.totalBytes)} (${dep.progressPercent ?? 0}%)`
                        : formatBytes(dep.downloadedBytes)}
                    </Typography>
                  )}
                </Stack>
              </Paper>
            )}

          {dep?.phase === 'failed' && dep.error && (
            <Alert
              severity="error"
              action={
                <Button
                  color="inherit"
                  size="small"
                  variant="outlined"
                  disabled={dependencyBusy}
                  onClick={() => void handleStartDownload()}
                >
                  {t('layout.applicationProxy.dependency.retry')}
                </Button>
              }
            >
              <AlertTitle>
                {t('layout.applicationProxy.dependency.failed')}
              </AlertTitle>
              {dep.error}
            </Alert>
          )}

          {dep?.phase === 'cancelled' && (
            <Alert severity="info">
              {t('layout.applicationProxy.dependency.cancelled')}
            </Alert>
          )}

          {/* Available Compatible Update Banner (only shown when user checked and found one) */}
          {pb?.installed &&
            pb.compatible &&
            pb.signatureValid &&
            dep?.updateAvailable &&
            dep.availableRelease &&
            dep.phase === 'idle' && (
              <Alert
                severity="info"
                action={
                  <Button
                    color="inherit"
                    size="small"
                    variant="outlined"
                    disabled={dependencyBusy}
                    startIcon={<SystemUpdateAltRounded />}
                    onClick={() =>
                      void handleStartDownload(dep.availableRelease?.version)
                    }
                  >
                    {t('layout.applicationProxy.dependency.updateTo', {
                      version: dep.availableRelease.version,
                    })}
                  </Button>
                }
              >
                <AlertTitle>
                  {t(
                    'layout.applicationProxy.dependency.updateAvailableTitle',
                    {
                      version: dep.availableRelease.version,
                    },
                  )}
                </AlertTitle>
                {t(
                  'layout.applicationProxy.dependency.updateAvailableDescription',
                  { current: pb.version ?? '-' },
                )}
              </Alert>
            )}

          {/* Network Extension Authorization Guidance */}
          {needsExtensionBanner && pb && (
            <Alert
              severity={
                pb.extensionStatus === 'needsReboot' ? 'warning' : 'info'
              }
              action={
                <Stack
                  direction="row"
                  spacing={1}
                  sx={{ alignItems: 'center' }}
                >
                  {pb.extensionStatus === 'notApproved' && (
                    <Button
                      color="inherit"
                      size="small"
                      variant="outlined"
                      disabled={depActionPending}
                      onClick={() => void handleRequestApproval()}
                    >
                      {t('layout.applicationProxy.extension.authorizeButton')}
                    </Button>
                  )}
                  {pb.extensionStatus !== 'needsReboot' && (
                    <Button
                      color="inherit"
                      size="small"
                      variant="outlined"
                      startIcon={<SettingsRounded />}
                      onClick={() => void handleOpenExtensionSettings()}
                    >
                      {t(
                        'layout.applicationProxy.extension.openSettingsButton',
                      )}
                    </Button>
                  )}
                </Stack>
              }
            >
              <AlertTitle>
                {pb.extensionStatus === 'waitingForApproval'
                  ? t('layout.applicationProxy.extension.waitingApprovalTitle')
                  : pb.extensionStatus === 'waitingNetworkPermission'
                    ? t('layout.applicationProxy.extension.waitingNetworkTitle')
                    : pb.extensionStatus === 'needsReboot'
                      ? t('layout.applicationProxy.extension.needsRebootTitle')
                      : t(
                          'layout.applicationProxy.extension.needsApprovalTitle',
                        )}
              </AlertTitle>
              <Typography variant="body2">
                {pb.extensionStatus === 'waitingForApproval'
                  ? t(
                      'layout.applicationProxy.extension.waitingApprovalDescription',
                    )
                  : pb.extensionStatus === 'waitingNetworkPermission'
                    ? t(
                        'layout.applicationProxy.extension.waitingNetworkDescription',
                      )
                    : pb.extensionStatus === 'needsReboot'
                      ? t(
                          'layout.applicationProxy.extension.needsRebootDescription',
                        )
                      : t(
                          'layout.applicationProxy.extension.needsApprovalDescription',
                        )}
              </Typography>
              {(pb.extensionStatus === 'waitingForApproval' ||
                pb.extensionStatus === 'waitingNetworkPermission') && (
                <LinearProgress sx={{ mt: 1 }} />
              )}
            </Alert>
          )}

          {pb?.installed && pb.guiRunning && (
            <Alert severity="warning">
              <AlertTitle>
                {t('layout.applicationProxy.install.guiRunningTitle')}
              </AlertTitle>
              {t('layout.applicationProxy.install.guiRunningDescription')}
            </Alert>
          )}

          {stats?.tunConflict && (
            <Alert severity="warning">
              {t('layout.applicationProxy.warnings.tunConflict')}
            </Alert>
          )}

          {stats?.systemProxy && settings?.enabled && (
            <Alert severity="info">
              {t('layout.applicationProxy.warnings.systemProxyActive')}
            </Alert>
          )}

          {stats?.error && <Alert severity="error">{stats.error}</Alert>}

          {/* Main Control Card */}
          <Paper variant="outlined" sx={{ p: 2, borderRadius: 2 }}>
            <Stack
              direction={{ xs: 'column', sm: 'row' }}
              spacing={1.5}
              sx={{
                justifyContent: 'space-between',
                alignItems: { xs: 'flex-start', sm: 'center' },
              }}
            >
              <Box>
                <Stack
                  direction="row"
                  spacing={1}
                  sx={{ alignItems: 'center', flexWrap: 'wrap' }}
                >
                  <Typography variant="subtitle1" sx={{ fontWeight: 600 }}>
                    {t('layout.applicationProxy.control.enableTitle')}
                  </Typography>
                  <Chip
                    size="small"
                    color={statusChip.color}
                    label={statusChip.label}
                  />
                  {stats?.secondaryCoreRunning && (
                    <Chip
                      size="small"
                      color="info"
                      variant="outlined"
                      label={t('layout.applicationProxy.status.secondaryCore', {
                        count: stats.secondaryCoreListeners,
                      })}
                    />
                  )}
                </Stack>
                <Typography variant="body2" color="text.secondary">
                  {t('layout.applicationProxy.control.enableDescription')}
                </Typography>
              </Box>
              <Switch
                checked={settings?.enabled ?? false}
                disabled={
                  saving || dependencyBusy || !settings || stats?.tunConflict
                }
                onChange={(_, checked) => handleToggleEnable(checked)}
              />
            </Stack>

            <Divider sx={{ my: 1.5 }} />

            <Stack
              direction="row"
              sx={{ justifyContent: 'space-between', alignItems: 'center' }}
            >
              <Box>
                <Typography variant="body2" sx={{ fontWeight: 500 }}>
                  {t('layout.applicationProxy.control.sendDomainTitle')}
                </Typography>
                <Typography variant="caption" color="text.secondary">
                  {t('layout.applicationProxy.control.sendDomainDescription')}
                </Typography>
              </Box>
              <Switch
                size="small"
                checked={settings?.sendDomainToProxy ?? true}
                disabled={saving || !settings}
                onChange={(_, checked) => {
                  if (settings) {
                    void persist({ ...settings, sendDomainToProxy: checked })
                  }
                }}
              />
            </Stack>
          </Paper>

          {/* Application Rules */}
          <Paper variant="outlined" sx={{ p: 2, borderRadius: 2 }}>
            <Stack
              direction={{ xs: 'column', sm: 'row' }}
              spacing={1}
              sx={{
                mb: 1.5,
                justifyContent: 'space-between',
                alignItems: { xs: 'flex-start', sm: 'center' },
              }}
            >
              <Box>
                <Typography variant="subtitle1" sx={{ fontWeight: 600 }}>
                  {t('layout.applicationProxy.rules.title')}
                </Typography>
                <Typography variant="caption" color="text.secondary">
                  {t('layout.applicationProxy.rules.subtitle')}
                </Typography>
              </Box>
              <Stack direction="row" spacing={1}>
                <Button
                  size="small"
                  variant="outlined"
                  startIcon={<AppsRounded />}
                  onClick={openAppPicker}
                >
                  {t('layout.applicationProxy.rules.pickInstalled')}
                </Button>
                <Button
                  size="small"
                  variant="contained"
                  startIcon={<AddRounded />}
                  onClick={() => openNewRuleDialog()}
                >
                  {t('layout.applicationProxy.rules.addRule')}
                </Button>
              </Stack>
            </Stack>

            {settings && settings.rules.length > 0 ? (
              <Stack spacing={1}>
                {settings.rules.map((rule, index) => (
                  <Paper
                    key={
                      rule.id ||
                      `${rule.pattern}-${rule.targetHosts}-${rule.targetPorts}-${rule.protocol}`
                    }
                    variant="outlined"
                    sx={{
                      p: 1.5,
                      borderRadius: 1.5,
                      opacity: rule.enabled ? 1 : 0.6,
                    }}
                  >
                    <Stack
                      direction={{ xs: 'column', sm: 'row' }}
                      spacing={1}
                      sx={{
                        justifyContent: 'space-between',
                        alignItems: { xs: 'flex-start', sm: 'center' },
                      }}
                    >
                      <Stack spacing={0.5} sx={{ minWidth: 0 }}>
                        <Stack
                          direction="row"
                          spacing={1}
                          sx={{ alignItems: 'center', flexWrap: 'wrap' }}
                        >
                          <Typography
                            variant="subtitle2"
                            sx={{ fontWeight: 600 }}
                          >
                            {rule.name}
                          </Typography>
                          <Chip
                            size="small"
                            color={routeChipColor(rule)}
                            label={formatRouteLabel(rule)}
                          />
                          {rule.protocol !== 'both' && (
                            <Chip
                              size="small"
                              variant="outlined"
                              label={rule.protocol.toUpperCase()}
                            />
                          )}
                          {rule.targetHosts !== '*' && (
                            <Chip
                              size="small"
                              variant="outlined"
                              label={`Host: ${rule.targetHosts}`}
                            />
                          )}
                          {rule.targetPorts !== '*' && (
                            <Chip
                              size="small"
                              variant="outlined"
                              label={`Port: ${rule.targetPorts}`}
                            />
                          )}
                        </Stack>
                        <Typography
                          variant="caption"
                          color="text.secondary"
                          sx={{ fontFamily: 'monospace' }}
                        >
                          {rule.pattern}
                        </Typography>
                      </Stack>

                      <Stack
                        direction="row"
                        spacing={0.5}
                        sx={{ alignItems: 'center' }}
                      >
                        <Switch
                          size="small"
                          checked={rule.enabled}
                          disabled={saving}
                          onChange={(_, checked) =>
                            void handleToggleRule(index, checked)
                          }
                        />
                        <IconButton
                          size="small"
                          disabled={saving || index === 0}
                          onClick={() => void handleMoveRule(index, -1)}
                        >
                          <ArrowUpwardRounded fontSize="small" />
                        </IconButton>
                        <IconButton
                          size="small"
                          disabled={
                            saving || index === settings.rules.length - 1
                          }
                          onClick={() => void handleMoveRule(index, 1)}
                        >
                          <ArrowDownwardRounded fontSize="small" />
                        </IconButton>
                        <IconButton
                          size="small"
                          disabled={saving}
                          onClick={() => openEditRuleDialog(index)}
                        >
                          <EditOutlined fontSize="small" />
                        </IconButton>
                        <IconButton
                          size="small"
                          color="error"
                          disabled={saving}
                          onClick={() => void handleDeleteRule(index)}
                        >
                          <DeleteOutlineRounded fontSize="small" />
                        </IconButton>
                      </Stack>
                    </Stack>
                  </Paper>
                ))}
              </Stack>
            ) : (
              <Typography
                variant="body2"
                color="text.secondary"
                sx={{ py: 2, textAlign: 'center' }}
              >
                {t('layout.applicationProxy.rules.empty')}
              </Typography>
            )}
          </Paper>

          {/* Custom Rule Sets */}
          <Paper variant="outlined" sx={{ p: 2, borderRadius: 2 }}>
            <Stack
              direction="row"
              sx={{
                mb: 1.5,
                justifyContent: 'space-between',
                alignItems: 'center',
              }}
            >
              <Box>
                <Typography variant="subtitle1" sx={{ fontWeight: 600 }}>
                  {t('layout.applicationProxy.ruleSets.title')}
                </Typography>
                <Typography variant="caption" color="text.secondary">
                  {t('layout.applicationProxy.ruleSets.subtitle')}
                </Typography>
              </Box>
              <Button
                size="small"
                variant="outlined"
                startIcon={<RuleFolderOutlined />}
                onClick={openNewRuleSetDialog}
              >
                {t('layout.applicationProxy.ruleSets.add')}
              </Button>
            </Stack>

            {settings && settings.ruleSets.length > 0 ? (
              <Stack spacing={1}>
                {settings.ruleSets.map((set) => (
                  <Paper
                    key={set.id}
                    variant="outlined"
                    sx={{ p: 1.5, borderRadius: 1.5 }}
                  >
                    <Stack
                      direction="row"
                      sx={{
                        justifyContent: 'space-between',
                        alignItems: 'center',
                      }}
                    >
                      <Box>
                        <Stack
                          direction="row"
                          spacing={1}
                          sx={{ alignItems: 'center' }}
                        >
                          <Typography
                            variant="subtitle2"
                            sx={{ fontWeight: 600 }}
                          >
                            {set.name}
                          </Typography>
                          <Chip
                            size="small"
                            variant="outlined"
                            label={t('layout.applicationProxy.ruleSets.count', {
                              count: set.rules.length,
                            })}
                          />
                        </Stack>
                        <Typography
                          variant="caption"
                          color="text.secondary"
                          sx={{ fontFamily: 'monospace' }}
                        >
                          {set.id}
                        </Typography>
                      </Box>
                      <Stack direction="row" spacing={0.5}>
                        <IconButton
                          size="small"
                          disabled={saving}
                          onClick={() => openEditRuleSetDialog(set)}
                        >
                          <EditOutlined fontSize="small" />
                        </IconButton>
                        <IconButton
                          size="small"
                          color="error"
                          disabled={saving}
                          onClick={() => void handleDeleteRuleSet(set.id)}
                        >
                          <DeleteOutlineRounded fontSize="small" />
                        </IconButton>
                      </Stack>
                    </Stack>
                  </Paper>
                ))}
              </Stack>
            ) : (
              <Typography
                variant="body2"
                color="text.secondary"
                sx={{ py: 1.5, textAlign: 'center' }}
              >
                {t('layout.applicationProxy.ruleSets.empty')}
              </Typography>
            )}
          </Paper>

          {/* Collapsed Engine & Updates Section (keeps daily usage clean) */}
          {pb && dep && (
            <Accordion variant="outlined" sx={{ borderRadius: 2 }}>
              <AccordionSummary expandIcon={<ExpandMoreRounded />}>
                <Stack
                  direction="row"
                  spacing={1}
                  sx={{ alignItems: 'center', flexWrap: 'wrap' }}
                >
                  <Typography variant="subtitle2">
                    {t('layout.applicationProxy.dependency.sectionTitle')}
                  </Typography>
                  <Chip
                    size="small"
                    variant="outlined"
                    color={pb.status === 'ready' ? 'success' : 'default'}
                    label={
                      pb.installed && pb.version
                        ? `${pb.status === 'ready' ? t('layout.applicationProxy.dependency.readyShort') : ''} v${pb.version}`.trim()
                        : t(
                            'layout.applicationProxy.dependency.notInstalledShort',
                          )
                    }
                  />
                  {dep.updateAvailable && dep.availableRelease && (
                    <Chip
                      size="small"
                      color="info"
                      label={t('layout.applicationProxy.dependency.updateTo', {
                        version: dep.availableRelease.version,
                      })}
                    />
                  )}
                </Stack>
              </AccordionSummary>
              <AccordionDetails>
                <Stack spacing={1.5}>
                  <Stack
                    direction={{ xs: 'column', sm: 'row' }}
                    spacing={2}
                    sx={{ flexWrap: 'wrap' }}
                  >
                    <Box>
                      <Typography variant="caption" color="text.secondary">
                        {t(
                          'layout.applicationProxy.dependency.installedVersion',
                        )}
                      </Typography>
                      <Typography variant="body2">
                        {pb.installed
                          ? `v${pb.version ?? 'unknown'}`
                          : t(
                              'layout.applicationProxy.dependency.notInstalledShort',
                            )}
                      </Typography>
                    </Box>
                    <Box>
                      <Typography variant="caption" color="text.secondary">
                        {t(
                          'layout.applicationProxy.dependency.compatibleRange',
                        )}
                      </Typography>
                      <Typography variant="body2">
                        {pb.minCompatibleVersion} – {pb.maxCompatibleMajor}.x
                      </Typography>
                    </Box>
                    {dep.availableRelease && (
                      <Box>
                        <Typography variant="caption" color="text.secondary">
                          {t(
                            'layout.applicationProxy.dependency.availableVersion',
                          )}
                        </Typography>
                        <Typography variant="body2">
                          v{dep.availableRelease.version}
                        </Typography>
                      </Box>
                    )}
                    {pb.installed && (
                      <Box>
                        <Typography variant="caption" color="text.secondary">
                          {t(
                            'layout.applicationProxy.dependency.signatureLabel',
                          )}
                        </Typography>
                        <Typography variant="body2">
                          {pb.signatureValid
                            ? t(
                                'layout.applicationProxy.dependency.signatureVerified',
                                { team: pb.signatureTeamId ?? 'L4HJT32Z59' },
                              )
                            : t(
                                'layout.applicationProxy.dependency.signatureInvalid',
                              )}
                        </Typography>
                      </Box>
                    )}
                    {pb.installed && (
                      <Box>
                        <Typography variant="caption" color="text.secondary">
                          {t(
                            'layout.applicationProxy.dependency.extensionLabel',
                          )}
                        </Typography>
                        <Typography variant="body2">
                          {formatExtensionStatus(pb.extensionStatus)}
                        </Typography>
                      </Box>
                    )}
                  </Stack>

                  {dep.latestIncompatibleVersion && (
                    <Typography variant="caption" color="text.secondary">
                      {t(
                        'layout.applicationProxy.dependency.incompatibleSkipped',
                        { version: dep.latestIncompatibleVersion },
                      )}
                    </Typography>
                  )}

                  <Stack
                    direction="row"
                    spacing={1}
                    sx={{ flexWrap: 'wrap', alignItems: 'center' }}
                  >
                    <Button
                      size="small"
                      variant="outlined"
                      disabled={dependencyBusy}
                      startIcon={<RefreshRounded />}
                      onClick={() => void handleCheckUpdate()}
                    >
                      {t('layout.applicationProxy.dependency.checkUpdates')}
                    </Button>
                    {dep.updateAvailable && dep.availableRelease && (
                      <Button
                        size="small"
                        variant="contained"
                        disabled={dependencyBusy}
                        startIcon={<SystemUpdateAltRounded />}
                        onClick={() =>
                          void handleStartDownload(
                            dep.availableRelease?.version,
                          )
                        }
                      >
                        {t('layout.applicationProxy.dependency.updateTo', {
                          version: dep.availableRelease.version,
                        })}
                      </Button>
                    )}
                    {pb.installed && (
                      <Button
                        size="small"
                        variant="outlined"
                        startIcon={<SettingsRounded />}
                        onClick={() => void handleOpenExtensionSettings()}
                      >
                        {t(
                          'layout.applicationProxy.extension.openSettingsButton',
                        )}
                      </Button>
                    )}
                    <Button
                      size="small"
                      variant="text"
                      startIcon={<OpenInNewRounded />}
                      onClick={() =>
                        void handleOpenExternal(
                          dep.projectUrl || PROXYBRIDGE_PROJECT_URL,
                        )
                      }
                    >
                      {t('layout.applicationProxy.install.githubButton')}
                    </Button>
                  </Stack>

                  <Divider />

                  <Typography variant="caption" color="text.secondary">
                    {t('layout.applicationProxy.dependency.attribution', {
                      license: dep.licenseNotice,
                    })}
                  </Typography>
                </Stack>
              </AccordionDetails>
            </Accordion>
          )}

          {/* ProxyBridge CLI Logs */}
          <Accordion variant="outlined" sx={{ borderRadius: 2 }}>
            <AccordionSummary expandIcon={<ExpandMoreRounded />}>
              <Typography variant="subtitle2">
                {t('layout.applicationProxy.logs.title')} (
                {stats?.recentLogs.length ?? 0})
              </Typography>
            </AccordionSummary>
            <AccordionDetails>
              {stats && stats.recentLogs.length > 0 ? (
                <Box
                  component="pre"
                  sx={{
                    m: 0,
                    p: 1.5,
                    maxHeight: 240,
                    overflow: 'auto',
                    fontSize: 12,
                    fontFamily: 'monospace',
                    bgcolor: 'action.hover',
                    borderRadius: 1,
                    whiteSpace: 'pre-wrap',
                    wordBreak: 'break-all',
                  }}
                >
                  {stats.recentLogs.join('\n')}
                </Box>
              ) : (
                <Typography variant="body2" color="text.secondary">
                  {t('layout.applicationProxy.logs.empty')}
                </Typography>
              )}
            </AccordionDetails>
          </Accordion>
        </Stack>
      )}

      {/* First-Time Enable Setup Confirmation Dialog */}
      <Dialog
        open={firstEnableDialogOpen}
        onClose={() => setFirstEnableDialogOpen(false)}
        fullWidth
        maxWidth="xs"
      >
        <DialogTitle>
          {t('layout.applicationProxy.dependency.firstEnablePromptTitle')}
        </DialogTitle>
        <DialogContent>
          <Typography variant="body2" color="text.secondary">
            {t(
              'layout.applicationProxy.dependency.firstEnablePromptDescription',
            )}
          </Typography>
        </DialogContent>
        <DialogActions>
          <Button onClick={() => setFirstEnableDialogOpen(false)}>
            {t('layout.applicationProxy.dialog.cancel')}
          </Button>
          <Button
            variant="contained"
            startIcon={<DownloadRounded />}
            onClick={handleConfirmFirstEnable}
          >
            {t('layout.applicationProxy.dependency.firstEnableConfirm')}
          </Button>
        </DialogActions>
      </Dialog>

      {/* Verified Package Pre-Install Confirmation Dialog */}
      <Dialog
        open={confirmInstallOpen}
        onClose={() => {
          if (!dependencyBusy) void handleCancelDownload()
        }}
        fullWidth
        maxWidth="sm"
      >
        <DialogTitle>
          <Stack direction="row" spacing={1} sx={{ alignItems: 'center' }}>
            <VerifiedUserOutlined color="success" />
            <span>{t('layout.applicationProxy.dependency.confirmTitle')}</span>
          </Stack>
        </DialogTitle>
        <DialogContent>
          <Stack spacing={1.5} sx={{ mt: 0.5 }}>
            <Typography variant="body2" color="text.secondary">
              {t('layout.applicationProxy.dependency.confirmDescription')}
            </Typography>
            {verifiedPkg && (
              <Paper variant="outlined" sx={{ p: 1.5, borderRadius: 1.5 }}>
                <Stack spacing={0.75}>
                  <Stack
                    direction="row"
                    spacing={1}
                    sx={{ justifyContent: 'space-between' }}
                  >
                    <Typography variant="caption" color="text.secondary">
                      {t('layout.applicationProxy.dependency.confirmVersion')}
                    </Typography>
                    <Typography variant="body2" sx={{ fontWeight: 600 }}>
                      v{verifiedPkg.version}
                    </Typography>
                  </Stack>
                  <Stack
                    direction="row"
                    spacing={1}
                    sx={{ justifyContent: 'space-between' }}
                  >
                    <Typography variant="caption" color="text.secondary">
                      {t('layout.applicationProxy.dependency.confirmAsset')}
                    </Typography>
                    <Typography
                      variant="caption"
                      sx={{ fontFamily: 'monospace' }}
                    >
                      {verifiedPkg.assetName}
                    </Typography>
                  </Stack>
                  <Stack
                    direction="row"
                    spacing={1}
                    sx={{ justifyContent: 'space-between' }}
                  >
                    <Typography variant="caption" color="text.secondary">
                      {t('layout.applicationProxy.dependency.confirmSigner')}
                    </Typography>
                    <Typography variant="caption">
                      {verifiedPkg.signerAuthority}
                    </Typography>
                  </Stack>
                  {verifiedPkg.notarized && (
                    <Stack
                      direction="row"
                      spacing={0.5}
                      sx={{ alignItems: 'center', color: 'success.main' }}
                    >
                      <CheckCircleOutlineRounded fontSize="small" />
                      <Typography variant="caption" sx={{ fontWeight: 600 }}>
                        {t(
                          'layout.applicationProxy.dependency.confirmNotarized',
                        )}
                      </Typography>
                    </Stack>
                  )}
                  <Box>
                    <Typography variant="caption" color="text.secondary">
                      {t('layout.applicationProxy.dependency.confirmSha256')}
                    </Typography>
                    <Typography
                      variant="caption"
                      sx={{
                        display: 'block',
                        fontFamily: 'monospace',
                        wordBreak: 'break-all',
                      }}
                    >
                      {verifiedPkg.sha256}
                    </Typography>
                  </Box>
                </Stack>
              </Paper>
            )}
          </Stack>
        </DialogContent>
        <DialogActions>
          <Button
            disabled={dependencyBusy}
            onClick={() => void handleCancelDownload()}
          >
            {t('layout.applicationProxy.dialog.cancel')}
          </Button>
          <Button
            variant="contained"
            disabled={dependencyBusy}
            onClick={() => void handleConfirmInstall()}
          >
            {t('layout.applicationProxy.dependency.confirmInstallButton')}
          </Button>
        </DialogActions>
      </Dialog>

      {/* Installed macOS App Picker Dialog */}
      <Dialog
        open={pickerOpen}
        onClose={() => setPickerOpen(false)}
        fullWidth
        maxWidth="sm"
      >
        <DialogTitle>
          {t('layout.applicationProxy.rules.pickInstalled')}
        </DialogTitle>
        <DialogContent>
          <TextField
            fullWidth
            size="small"
            margin="dense"
            placeholder={t('layout.applicationProxy.rules.searchApps')}
            value={pickerSearch}
            onChange={(event) => setPickerSearch(event.target.value)}
          />
          {loadingApps ? (
            <Typography
              variant="body2"
              color="text.secondary"
              sx={{ py: 3, textAlign: 'center' }}
            >
              {t('layout.applicationProxy.rules.loadingApps')}
            </Typography>
          ) : filteredApps.length === 0 ? (
            <Typography
              variant="body2"
              color="text.secondary"
              sx={{ py: 3, textAlign: 'center' }}
            >
              {t('layout.applicationProxy.rules.noAppsFound')}
            </Typography>
          ) : (
            <List dense sx={{ maxHeight: 360, overflow: 'auto', mt: 1 }}>
              {filteredApps.map((app) => (
                <ListItemButton
                  key={app.bundleId}
                  onClick={() => {
                    setPickerOpen(false)
                    openNewRuleDialog(app)
                  }}
                >
                  <ListItemText
                    primary={app.name}
                    secondary={app.bundleId}
                    slotProps={{
                      secondary: { sx: { fontFamily: 'monospace' } },
                    }}
                  />
                </ListItemButton>
              ))}
            </List>
          )}
        </DialogContent>
        <DialogActions>
          <Button onClick={() => setPickerOpen(false)}>
            {t('layout.applicationProxy.dialog.cancel')}
          </Button>
        </DialogActions>
      </Dialog>

      {/* Add / Edit Application Rule Dialog */}
      <Dialog
        open={ruleDialogOpen}
        onClose={() => setRuleDialogOpen(false)}
        fullWidth
        maxWidth="sm"
      >
        <DialogTitle>
          {editingRuleIndex === null
            ? t('layout.applicationProxy.rules.addRule')
            : t('layout.applicationProxy.rules.editRule')}
        </DialogTitle>
        <DialogContent>
          <Stack spacing={2} sx={{ mt: 1 }}>
            <TextField
              size="small"
              label={t('layout.applicationProxy.fields.name')}
              value={ruleDraft.name}
              onChange={(event) =>
                setRuleDraft((prev) => ({ ...prev, name: event.target.value }))
              }
              required
            />
            <TextField
              size="small"
              label={t('layout.applicationProxy.fields.pattern')}
              helperText={t('layout.applicationProxy.fields.patternHint')}
              value={ruleDraft.pattern}
              onChange={(event) =>
                setRuleDraft((prev) => ({
                  ...prev,
                  pattern: event.target.value,
                }))
              }
              required
            />

            <Stack direction="row" spacing={1.5}>
              <FormControl size="small" fullWidth>
                <InputLabel>
                  {t('layout.applicationProxy.fields.action')}
                </InputLabel>
                <Select
                  label={t('layout.applicationProxy.fields.action')}
                  value={ruleDraft.action}
                  onChange={(event) => {
                    const action = event.target.value as ApplicationAction
                    setRuleDraft((prev) => ({
                      ...prev,
                      action,
                      ...(action !== 'proxy'
                        ? { routeMode: 'default', routeTarget: '' }
                        : {}),
                    }))
                  }}
                >
                  <MenuItem value="proxy">
                    {t('layout.applicationProxy.actions.proxy')}
                  </MenuItem>
                  <MenuItem value="direct">
                    {t('layout.applicationProxy.actions.direct')}
                  </MenuItem>
                  <MenuItem value="block">
                    {t('layout.applicationProxy.actions.block')}
                  </MenuItem>
                </Select>
              </FormControl>

              <FormControl size="small" fullWidth>
                <InputLabel>
                  {t('layout.applicationProxy.fields.protocol')}
                </InputLabel>
                <Select
                  label={t('layout.applicationProxy.fields.protocol')}
                  value={ruleDraft.protocol}
                  onChange={(event) =>
                    setRuleDraft((prev) => ({
                      ...prev,
                      protocol: event.target.value as ApplicationProtocol,
                    }))
                  }
                >
                  <MenuItem value="both">TCP + UDP</MenuItem>
                  <MenuItem value="tcp">TCP</MenuItem>
                  <MenuItem value="udp">UDP</MenuItem>
                </Select>
              </FormControl>
            </Stack>

            {ruleDraft.action === 'proxy' && (
              <>
                <FormControl size="small" fullWidth>
                  <InputLabel>
                    {t('layout.applicationProxy.fields.routeMode')}
                  </InputLabel>
                  <Select
                    label={t('layout.applicationProxy.fields.routeMode')}
                    value={ruleDraft.routeMode}
                    onChange={(event) => {
                      const routeMode = event.target
                        .value as ApplicationRouteMode
                      setRuleDraft((prev) => ({
                        ...prev,
                        routeMode,
                        routeTarget:
                          routeMode === 'ruleSet'
                            ? (settings?.ruleSets[0]?.id ?? '')
                            : routeMode === 'globalNode'
                              ? (proxyTargetOptions[0] ?? '')
                              : '',
                      }))
                    }}
                  >
                    <MenuItem value="default">
                      {t('layout.applicationProxy.routeModes.defaultDesc')}
                    </MenuItem>
                    <MenuItem value="rule">
                      {t('layout.applicationProxy.routeModes.ruleDesc')}
                    </MenuItem>
                    <MenuItem value="globalNode">
                      {t('layout.applicationProxy.routeModes.globalNodeDesc')}
                    </MenuItem>
                    <MenuItem value="ruleSet">
                      {t('layout.applicationProxy.routeModes.ruleSetDesc')}
                    </MenuItem>
                  </Select>
                </FormControl>

                {ruleDraft.routeMode === 'globalNode' && (
                  <Autocomplete
                    freeSolo
                    size="small"
                    options={proxyTargetOptions}
                    value={ruleDraft.routeTarget}
                    onInputChange={(_, value) =>
                      setRuleDraft((prev) => ({ ...prev, routeTarget: value }))
                    }
                    renderInput={(params) => (
                      <TextField
                        {...params}
                        label={t('layout.applicationProxy.fields.proxyTarget')}
                        helperText={t(
                          'layout.applicationProxy.fields.proxyTargetHint',
                        )}
                      />
                    )}
                  />
                )}

                {ruleDraft.routeMode === 'ruleSet' && (
                  <FormControl size="small" fullWidth>
                    <InputLabel>
                      {t('layout.applicationProxy.fields.ruleSetTarget')}
                    </InputLabel>
                    <Select
                      label={t('layout.applicationProxy.fields.ruleSetTarget')}
                      value={ruleDraft.routeTarget}
                      onChange={(event) =>
                        setRuleDraft((prev) => ({
                          ...prev,
                          routeTarget: event.target.value,
                        }))
                      }
                    >
                      {(settings?.ruleSets ?? []).map((set) => (
                        <MenuItem key={set.id} value={set.id}>
                          {set.name} ({set.rules.length})
                        </MenuItem>
                      ))}
                    </Select>
                  </FormControl>
                )}
              </>
            )}

            <Stack direction="row" spacing={1.5}>
              <TextField
                size="small"
                fullWidth
                label={t('layout.applicationProxy.fields.targetHosts')}
                helperText={t('layout.applicationProxy.fields.targetHostsHint')}
                value={ruleDraft.targetHosts}
                onChange={(event) =>
                  setRuleDraft((prev) => ({
                    ...prev,
                    targetHosts: event.target.value,
                  }))
                }
              />
              <TextField
                size="small"
                fullWidth
                label={t('layout.applicationProxy.fields.targetPorts')}
                helperText={t('layout.applicationProxy.fields.targetPortsHint')}
                value={ruleDraft.targetPorts}
                onChange={(event) =>
                  setRuleDraft((prev) => ({
                    ...prev,
                    targetPorts: event.target.value,
                  }))
                }
              />
            </Stack>
          </Stack>
        </DialogContent>
        <DialogActions>
          <Button onClick={() => setRuleDialogOpen(false)}>
            {t('layout.applicationProxy.dialog.cancel')}
          </Button>
          <Button
            variant="contained"
            disabled={
              saving ||
              !ruleDraft.name.trim() ||
              !ruleDraft.pattern.trim() ||
              (ruleDraft.action === 'proxy' &&
                ruleDraft.routeMode === 'globalNode' &&
                !ruleDraft.routeTarget.trim()) ||
              (ruleDraft.action === 'proxy' &&
                ruleDraft.routeMode === 'ruleSet' &&
                !ruleDraft.routeTarget.trim())
            }
            onClick={() => void handleSaveRuleDraft()}
          >
            {t('layout.applicationProxy.dialog.save')}
          </Button>
        </DialogActions>
      </Dialog>

      {/* Add / Edit Custom Rule Set Dialog */}
      <Dialog
        open={ruleSetDialogOpen}
        onClose={() => setRuleSetDialogOpen(false)}
        fullWidth
        maxWidth="sm"
      >
        <DialogTitle>
          {ruleSetDraft.originalId === null
            ? t('layout.applicationProxy.ruleSets.add')
            : t('layout.applicationProxy.ruleSets.edit')}
        </DialogTitle>
        <DialogContent>
          <Stack spacing={2} sx={{ mt: 1 }}>
            <TextField
              size="small"
              label={t('layout.applicationProxy.ruleSets.nameLabel')}
              value={ruleSetDraft.name}
              onChange={(event) =>
                setRuleSetDraft((prev) => ({
                  ...prev,
                  name: event.target.value,
                }))
              }
              required
            />
            <TextField
              multiline
              minRows={8}
              maxRows={16}
              size="small"
              label={t('layout.applicationProxy.ruleSets.rulesLabel')}
              helperText={t('layout.applicationProxy.ruleSets.rulesHint')}
              value={ruleSetDraft.rulesText}
              onChange={(event) =>
                setRuleSetDraft((prev) => ({
                  ...prev,
                  rulesText: event.target.value,
                }))
              }
              slotProps={{
                input: { sx: { fontFamily: 'monospace', fontSize: 13 } },
              }}
            />
          </Stack>
        </DialogContent>
        <DialogActions>
          <Button onClick={() => setRuleSetDialogOpen(false)}>
            {t('layout.applicationProxy.dialog.cancel')}
          </Button>
          <Button
            variant="contained"
            disabled={saving || !ruleSetDraft.name.trim()}
            onClick={() => void handleSaveRuleSet()}
          >
            {t('layout.applicationProxy.dialog.save')}
          </Button>
        </DialogActions>
      </Dialog>
    </BasePage>
  )
}

export default ApplicationProxyPage
