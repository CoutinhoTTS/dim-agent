import { Toast } from "@heroui/react"
import { useCallback, useLayoutEffect, useState } from "react"
import { useToastStore, type Toast as StoreToast } from "../stores/toast"
import { translate } from "./i18n"
import { readLocale, useStoreValue } from "./stores"

export function ToastRegion() {
  useStoreValue(readLocale)
  const [toasts] = useState(useToastStore)
  const [queue] = useState(() => new Toast.Queue<StoreToast>({ exitDuration: 0 }))
  const visible = useStoreValue(useCallback(() => toasts.toasts.slice(), [toasts]))
  useLayoutEffect(() => {
    for (const { key, content } of queue.visibleToasts) {
      if (!visible.includes(content)) queue.close(key)
    }
    for (const toast of visible) {
      if (!queue.visibleToasts.some(item => item.content === toast)) queue.add(toast, { timeout: 0 })
    }
  }, [queue, visible])

  return <Toast.Provider queue={queue} placement="bottom end" className="rw-toasts" width="24rem" isExpanded>
    {({ toast: item }) => {
      const toast = item.content
      const variant = toast.tone === "info" ? "default" : toast.tone
      return <Toast toast={item} variant={variant}
        onPointerEnter={() => toasts.pause(toast.id)}
        onPointerLeave={(event) => { if (!event.currentTarget.contains(document.activeElement)) toasts.resume(toast.id) }}
        render={props => <div {...props} onFocusCapture={() => toasts.pause(toast.id)}
          onBlurCapture={(event) => {
            if (!event.currentTarget.contains(event.relatedTarget) && !event.currentTarget.matches(":hover")) toasts.resume(toast.id)
          }} />}>
        <Toast.Indicator variant={variant} />
        <Toast.Content className="rw-toast-message" role={toast.tone === "danger" ? "alert" : "status"}>
          <Toast.Title>{toast.title}</Toast.Title>
          {toast.description && <Toast.Description>{toast.description}</Toast.Description>}
        </Toast.Content>
        {toast.action && <Toast.ActionButton size="sm" variant="ghost" preventFocusOnPress onPress={() => {
          toasts.dismiss(toast.id)
          void toast.action?.run()
        }}>{toast.action.label}</Toast.ActionButton>}
        <Toast.CloseButton preventFocusOnPress aria-label={translate("common.dismiss")} onPress={() => toasts.dismiss(toast.id)} />
      </Toast>
    }}
  </Toast.Provider>
}
