import type { AccountUsage } from "../rpc/management"

export function topUpExpired({ status, expiresAt }: AccountUsage["topUps"][number]) {
  return status?.toLowerCase() === "expired" || (expiresAt !== undefined && Date.parse(expiresAt) <= Date.now())
}

export function topUpsDepleted(usage: AccountUsage) {
  return usage.topUps.every(pack => topUpExpired(pack) || (!pack.unlimited && pack.remainingUnits === 0))
}
