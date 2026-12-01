import {
  AddRounded,
  AppsRounded,
  ArrowDownwardRounded,
  ArrowUpwardRounded,
  ContentCopyRounded,
  DeleteOutlineRounded,
  DownloadRounded,
  EditOutlined,
  ExpandMoreRounded,
  OpenInNewRounded,
  RefreshRounded,
  RuleFolderOutlined,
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
  listInstalledApps,
  PROXYBRIDGE_RELEASES_URL,
  readApplicationProxy,
  saveApplicationProxy,
  type ApplicationAction,
  type ApplicationProtocol,
  type ApplicationRouteMode,
  type ApplicationRule,
  type ApplicationSettings,
  type CustomRuleSet,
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

const ApplicationProxyPage = () => {
  const { t } = useTranslation()
  const { data, mutate, isLoading } = useSWR(
    'application-proxy',
    readApplicationProxy,
    { refreshInterval: 2000 },
  )

  const [saving, setSaving] = useState(false)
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

  const handleOpenDownload = useCallback(async () => {
    const url = stats?.proxybridge.downloadUrl || PROXYBRIDGE_RELEASES_URL
    try {
      await openExternalUrl(url)
    } catch (error) {
      showNotice.error(error instanceof Error ? error.message : String(error))
    }
  }, [stats?.proxybridge.downloadUrl])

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

  return (
    <BasePage
      title={t('layout.applicationProxy.title')}
      header={
        <Stack direction="row" spacing={1} sx={{ alignItems: 'center' }}>
          <Button
            size="small"
            variant="outlined"
            startIcon={<OpenInNewRounded />}
            onClick={handleOpenDownload}
          >
            {t('layout.applicationProxy.install.githubButton')}
          </Button>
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
          {stats && !stats.proxybridge.installed && (
            <Alert
              severity="warning"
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
                    startIcon={<DownloadRounded />}
                    onClick={handleOpenDownload}
                  >
                    {t('layout.applicationProxy.install.downloadButton')}
                  </Button>
                  <Button
                    color="inherit"
                    size="small"
                    startIcon={<RefreshRounded />}
                    onClick={handleRefresh}
                  >
                    {t('layout.applicationProxy.install.recheck')}
                  </Button>
                </Stack>
              }
            >
              <AlertTitle>
                {t('layout.applicationProxy.install.missingTitle')}
              </AlertTitle>
              <Typography variant="body2" sx={{ mb: 1 }}>
                {t('layout.applicationProxy.install.missingDescription')}
              </Typography>
              <Stack direction="row" spacing={1} sx={{ alignItems: 'center' }}>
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

          {stats?.proxybridge.installed && stats.proxybridge.guiRunning && (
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
                  sx={{ alignItems: 'center' }}
                >
                  <Typography variant="subtitle1" sx={{ fontWeight: 600 }}>
                    {t('layout.applicationProxy.control.enableTitle')}
                  </Typography>
                  <Chip
                    size="small"
                    color={stats?.running ? 'success' : 'default'}
                    label={
                      stats?.running
                        ? t('layout.applicationProxy.status.running')
                        : t('layout.applicationProxy.status.stopped')
                    }
                  />
                  {stats?.proxybridge.installed && (
                    <Chip
                      size="small"
                      variant="outlined"
                      label={`ProxyBridge ${stats.proxybridge.version ? `v${stats.proxybridge.version}` : ''}`.trim()}
                    />
                  )}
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
                  saving ||
                  !settings ||
                  !stats?.proxybridge.installed ||
                  stats?.tunConflict
                }
                onChange={(_, checked) => {
                  if (settings) {
                    void persist({ ...settings, enabled: checked })
                  }
                }}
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
