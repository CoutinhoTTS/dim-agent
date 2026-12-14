import { AlertDialog, Button } from "@heroui/react"
import { watch } from "@vue/reactivity"
import { useCallback, useId, useLayoutEffect, useRef, useState } from "react"
import { translate } from "./i18n"
import { readOnline } from "./stores"

type Request = { message: string; snapshot: object | undefined; resolve: (accepted: boolean) => void }

export function useConfirmation(snapshot?: object) {
  const description = useId()
  const pending = useRef<Request | null>(null)
  const [request, setRequest] = useState<Request | null>(null)
  const confirm = useCallback((message: string) => new Promise<boolean>((resolve) => {
    if (pending.current) return resolve(false)
    pending.current = { message, snapshot, resolve }
    setRequest(pending.current)
  }), [snapshot])

  const finish = useCallback((request: Request | null, accepted: boolean) => {
    if (!request || pending.current !== request) return
    pending.current = null
    setRequest(null)
    request.resolve(accepted)
  }, [])

  useLayoutEffect(() => {
    const cancel = () => finish(pending.current, false)
    window.addEventListener("popstate", cancel, true)
    return () => {
      window.removeEventListener("popstate", cancel, true)
      pending.current?.resolve(false)
    }
  }, [finish])

  useLayoutEffect(() => {
    if (!request) return
    const cancel = () => finish(request, false)
    if (request.snapshot !== snapshot) return cancel()
    return watch(readOnline, cancel)
  }, [request, finish, snapshot])

  const dialog = request && <AlertDialog.Backdrop isOpen isKeyboardDismissDisabled={false} onOpenChange={open => { if (!open) finish(request, false) }}>
    <AlertDialog.Container placement="center">
      <AlertDialog.Dialog aria-describedby={description}>
        <AlertDialog.Header><AlertDialog.Heading>{translate("common.confirmAction")}</AlertDialog.Heading></AlertDialog.Header>
        <AlertDialog.Body><p id={description} className="whitespace-pre-wrap wrap-anywhere">{request.message}</p></AlertDialog.Body>
        <AlertDialog.Footer>
          <Button type="button" variant="tertiary" autoFocus onPress={() => finish(request, false)}>{translate("common.cancel")}</Button>
          <Button type="button" onPress={() => finish(request, true)}>{translate("common.confirm")}</Button>
        </AlertDialog.Footer>
      </AlertDialog.Dialog>
    </AlertDialog.Container>
  </AlertDialog.Backdrop>
  return [confirm, dialog] as const
}
