import { defineStore } from 'pinia'
import { ref } from 'vue'
import { invoke } from '@tauri-apps/api/core'
import { appDataDir, join } from '@tauri-apps/api/path'
import { encrypt, decrypt } from '~/utils/security'
import { TauriStoreAdapter } from '~/utils/store-adapter'

export interface Host {
    id: string
    name: string
    type: 'host' | 'folder'
    parentId: string | null
    host?: string
    port?: number
    username?: string
    encrypted_password?: string
    encrypted_password_v2?: string
    private_key_path?: string
}

export interface VaultStatus {
    available: boolean
    message: string
}

export interface VaultPurposeSsh {
    kind: 'SshPassword'
    host: string
    port: number
    user: string
}

interface LegacyMigrationItem {
    purpose: VaultPurposeSsh
    blob: string
}

interface MigratedItem {
    purpose: VaultPurposeSsh
    blob_v2: string
}

interface MigrationFailure {
    purpose: VaultPurposeSsh
    reason: string
}

interface MigrationReport {
    migrated: MigratedItem[]
    skipped_empty: VaultPurposeSsh[]
    failed: MigrationFailure[]
}

export interface VaultNotice {
    type: 'info' | 'warning' | 'error'
    message: string
}

const MIGRATION_DONE_KEY = 'vault_v2_migration_done'

export function makeSshPurpose(host?: string, port?: number, user?: string): VaultPurposeSsh {
    return {
        kind: 'SshPassword',
        host: String(host || ''),
        port: Number(port) || 22,
        user: String(user || ''),
    }
}

function purposeKey(p: { host?: string; port?: number; user?: string }): string {
    return `${String(p.host || '').toLowerCase()}|${Number(p.port) || 22}|${String(p.user || '')}`
}

function vaultUnavailableNoticeMessage(statusMessage: string): string {
    return `OS keyring vault is unavailable (${statusMessage}). Passwords are still stored with the legacy encryption method. On Linux, install and unlock gnome-keyring (or another Secret Service provider such as KWallet) and restart Airlock.`
}

export const useHostsStore = defineStore('hosts', () => {
    const hosts = ref<Host[]>([])
    const vaultStatus = ref<VaultStatus | null>(null)
    const vaultNotice = ref<VaultNotice | null>(null)
    let startupMigrationRan = false

    function dismissVaultNotice() {
        vaultNotice.value = null
    }

    async function checkVaultStatusLazy(force = false): Promise<VaultStatus> {
        if (!force && vaultStatus.value !== null) {
            return vaultStatus.value
        }
        try {
            const status = await invoke<VaultStatus>('vault_status')
            vaultStatus.value = status
            if (!status.available && !vaultNotice.value) {
                vaultNotice.value = {
                    type: 'warning',
                    message: vaultUnavailableNoticeMessage(status.message),
                }
            }
            return status
        } catch (e: any) {
            const fallback: VaultStatus = {
                available: false,
                message: typeof e === 'string' ? e : (e?.message || 'Vault status check failed'),
            }
            vaultStatus.value = fallback
            if (!vaultNotice.value) {
                vaultNotice.value = {
                    type: 'warning',
                    message: vaultUnavailableNoticeMessage(fallback.message),
                }
            }
            return fallback
        }
    }

    async function encryptDual(
        host: string,
        port: number,
        user: string,
        plaintext: string
    ): Promise<{ encrypted_password: string; encrypted_password_v2?: string }> {
        const encrypted_password = await encrypt(plaintext)
        const status = await checkVaultStatusLazy()
        if (status.available) {
            try {
                const purpose = makeSshPurpose(host, port, user)
                const encrypted_password_v2 = await invoke<string>('vault_encrypt_secret', {
                    purpose,
                    plaintext,
                })
                return { encrypted_password, encrypted_password_v2 }
            } catch (e) {
                console.error('Vault v2 encryption failed during save:', e)
            }
        }
        return { encrypted_password }
    }

    // Helper to get children of a node
    const getChildren = (parentId: string | null) => {
        return hosts.value.filter(h => h.parentId === parentId)
    }

    // Helper to recursively delete items
    const deleteRecursive = (id: string) => {
        const children = getChildren(id)
        children.forEach(child => deleteRecursive(child.id))
        hosts.value = hosts.value.filter(h => h.id !== id)
    }

    async function addHost(hostData: Omit<Host, 'id' | 'type' | 'encrypted_password' | 'encrypted_password_v2'> & { password?: string }) {
        const id = crypto.randomUUID()
        let encrypted_password = ''
        let encrypted_password_v2: string | undefined = undefined

        if (hostData.password) {
            const dual = await encryptDual(
                hostData.host || '',
                Number(hostData.port) || 22,
                hostData.username || '',
                hostData.password
            )
            encrypted_password = dual.encrypted_password
            encrypted_password_v2 = dual.encrypted_password_v2
        }

        const entry: Host = {
            id,
            type: 'host',
            parentId: hostData.parentId || null,
            name: hostData.name,
            host: hostData.host,
            port: hostData.port,
            username: hostData.username,
            encrypted_password,
            private_key_path: hostData.private_key_path,
        }
        if (encrypted_password_v2) {
            entry.encrypted_password_v2 = encrypted_password_v2
        }
        hosts.value.push(entry)
    }

    function addFolder(name: string, parentId: string | null = null) {
        const id = crypto.randomUUID()
        hosts.value.push({
            id,
            type: 'folder',
            parentId,
            name,
            host: '', // Placeholder
            port: 0, // Placeholder
            username: '' // Placeholder
        })
    }

    function removeItem(id: string) {
        deleteRecursive(id)
    }

    async function updateHost(id: string, updates: Partial<Host> & { password?: string }) {
        const index = hosts.value.findIndex(h => h.id === id)
        if (index === -1) return

        const existing = hosts.value[index]
        const identityChanged =
            (updates.host !== undefined && updates.host !== existing.host) ||
            (updates.port !== undefined && Number(updates.port) !== Number(existing.port)) ||
            (updates.username !== undefined && updates.username !== existing.username)

        const updated: Host = { ...existing, ...updates }
        delete (updated as any).password

        if (updates.password !== undefined && updates.password !== '') {
            const dual = await encryptDual(
                updated.host || '',
                Number(updated.port) || 22,
                updated.username || '',
                updates.password
            )
            updated.encrypted_password = dual.encrypted_password
            if (dual.encrypted_password_v2) {
                updated.encrypted_password_v2 = dual.encrypted_password_v2
            } else {
                delete updated.encrypted_password_v2
            }
        } else if (identityChanged) {
            // Host, port, or username changed without re-entering password:
            // clear encrypted_password_v2 because its AAD is bound to the old identity.
            delete updated.encrypted_password_v2
        }

        hosts.value[index] = updated
    }

    function updateFolder(id: string, name: string) {
        const index = hosts.value.findIndex(h => h.id === id)
        if (index === -1) return
        if (hosts.value[index].type !== 'folder') return

        hosts.value[index].name = name
    }

    async function getDecryptedPassword(id: string): Promise<string> {
        const host = hosts.value.find(h => h.id === id)
        if (!host || !host.encrypted_password) return ''
        return await decrypt(host.encrypted_password)
    }

    function replaceState(newHosts: Host[]) {
        hosts.value = newHosts
    }

    async function exportState() {
        // Deep copy to avoid mutating state
        const exportData = JSON.parse(JSON.stringify(hosts.value)) as Host[]

        // Decrypt passwords for export (uses legacy encrypted_password for backup compatibility)
        for (const host of exportData) {
            delete (host as any).encrypted_password_v2
            if (host.type === 'host' && host.encrypted_password) {
                try {
                    const plainPass = await decrypt(host.encrypted_password)
                    // @ts-ignore - Temporary property for export
                    host.password = plainPass
                    delete (host as any).encrypted_password
                } catch (e) {
                    console.error(`Failed to decrypt password for host ${host.name} during export`, e)
                    delete (host as any).encrypted_password
                }
            }
        }
        return exportData
    }

    async function importState(newHosts: any[]) {
        const processedHosts: Host[] = []

        for (const item of newHosts) {
            if (!item.id || !item.type) continue

            const host: Host = {
                id: item.id,
                name: item.name,
                type: item.type,
                parentId: item.parentId,
                host: item.host,
                port: item.port,
                username: item.username,
                private_key_path: item.private_key_path,
            }

            if (item.password) {
                const dual = await encryptDual(
                    host.host || '',
                    Number(host.port) || 22,
                    host.username || '',
                    item.password
                )
                host.encrypted_password = dual.encrypted_password
                if (dual.encrypted_password_v2) {
                    host.encrypted_password_v2 = dual.encrypted_password_v2
                }
            } else if (item.encrypted_password) {
                host.encrypted_password = item.encrypted_password
            }

            processedHosts.push(host)
        }

        hosts.value = processedHosts
    }

    async function runStartupVaultMigration() {
        if (startupMigrationRan) return
        startupMigrationRan = true

        try {
            const raw = await TauriStoreAdapter.getItem('hosts')
            await Promise.resolve()
            if (hosts.value.length === 0 && raw) {
                try {
                    const parsed = JSON.parse(raw)
                    if (parsed.hosts) hosts.value = parsed.hosts
                } catch (e) {
                    console.error('Vault migration: failed to parse hosts from store:', e)
                }
            }

            const alreadyDone = await TauriStoreAdapter.getItem(MIGRATION_DONE_KEY)
            if (alreadyDone === 'true') return

            const candidates = hosts.value.filter(
                h => h.type === 'host' && !h.encrypted_password_v2
            )
            // If no legacy hosts with encrypted_password exist, skip checking vault_status at startup
            if (!candidates.some(h => Boolean(h.encrypted_password))) {
                return
            }

            // Legacy passwords need migration: check vault_status first
            const status = await checkVaultStatusLazy(true)
            if (!status.available) {
                vaultNotice.value = {
                    type: 'warning',
                    message: vaultUnavailableNoticeMessage(status.message),
                }
                return
            }

            let legacyKeyB64 = await TauriStoreAdapter.getItem('airlock_master_key')
            if (!legacyKeyB64 && typeof localStorage !== 'undefined') {
                legacyKeyB64 = localStorage.getItem('airlock_master_key')
            }
            if (!legacyKeyB64) {
                vaultNotice.value = {
                    type: 'warning',
                    message: 'Legacy master key was not found; existing passwords were not migrated to the OS keyring vault.',
                }
                return
            }

            // Flush store before creating pre-vault backup
            await TauriStoreAdapter.flush()
            const backupId = await invoke<string>('backup_store_file')
            let backupLocation = backupId
            try {
                const dir = await appDataDir()
                backupLocation = await join(dir, backupId)
            } catch {
                // Keep filename fallback
            }

            const items: LegacyMigrationItem[] = candidates.map(h => ({
                purpose: makeSshPurpose(h.host, h.port, h.username),
                blob: h.encrypted_password || '',
            }))

            const report = await invoke<MigrationReport>('vault_migrate_legacy', {
                legacyKeyB64,
                items,
            })

            // Match returned v2 blobs back to candidate hosts (preserve legacy fields)
            const queueByPurpose = new Map<string, string[]>()
            for (const m of report.migrated) {
                const k = purposeKey(m.purpose)
                const list = queueByPurpose.get(k) || []
                list.push(m.blob_v2)
                queueByPurpose.set(k, list)
            }

            const migratedHosts: Host[] = []
            for (const h of candidates) {
                const k = purposeKey({ host: h.host, port: h.port, user: h.username })
                const list = queueByPurpose.get(k)
                if (list && list.length > 0) {
                    const blobV2 = list.shift()!
                    h.encrypted_password_v2 = blobV2
                    migratedHosts.push(h)
                }
            }

            // Save store with newly written v2 blobs (additive: nothing removed)
            await TauriStoreAdapter.setItem('hosts', JSON.stringify({ hosts: hosts.value }))

            // Verify every migrated host via vault_verify
            const verifyFailedHosts: string[] = []
            let verifiedCount = 0
            for (const h of migratedHosts) {
                const purpose = makeSshPurpose(h.host, h.port, h.username)
                let verified = false
                try {
                    verified = await invoke<boolean>('vault_verify', {
                        purpose,
                        blob: h.encrypted_password_v2,
                    })
                } catch {
                    verified = false
                }
                if (!verified) {
                    delete h.encrypted_password_v2
                    verifyFailedHosts.push(h.name || `${h.username}@${h.host}`)
                } else {
                    verifiedCount++
                }
            }

            if (verifyFailedHosts.length > 0) {
                await TauriStoreAdapter.setItem('hosts', JSON.stringify({ hosts: hosts.value }))
            }

            await TauriStoreAdapter.setItem(MIGRATION_DONE_KEY, 'true')

            const totalFailed = report.failed.length + verifyFailedHosts.length
            const skippedCount = report.skipped_empty.length
            let msg = `Vault migration complete: ${verifiedCount} migrated, ${skippedCount} skipped, ${totalFailed} failed. Backup saved at: ${backupLocation}`
            if (verifyFailedHosts.length > 0) {
                msg += ` (Verification failed and v2 field removed for: ${verifyFailedHosts.join(', ')})`
            }

            vaultNotice.value = {
                type: totalFailed > 0 ? 'warning' : 'info',
                message: msg,
            }
        } catch (e: any) {
            console.error('Startup vault migration error:', e)
            vaultNotice.value = {
                type: 'error',
                message: `Vault migration failed (${typeof e === 'string' ? e : (e?.message || 'unknown error')}). Passwords remain stored with the legacy method.`,
            }
        }
    }

    return {
        hosts,
        vaultStatus,
        vaultNotice,
        dismissVaultNotice,
        checkVaultStatusLazy,
        addHost,
        addFolder,
        removeItem,
        updateHost,
        updateFolder,
        getDecryptedPassword,
        getChildren,
        replaceState,
        exportState,
        importState,
        runStartupVaultMigration,
    }
}, {
    persist: {
        storage: TauriStoreAdapter,
    },
})
