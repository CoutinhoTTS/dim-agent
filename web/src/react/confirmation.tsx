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

  const finish = useCallback((accepted: boolean) => {
    if (!request || pending.current !== request) return
    pending.current = null
    setRequest(null)
    request.resolve(accepted)
  }, [request])

  useLayoutEffect(() => {
    if (!request) return
    const cancel = () => finish(false)
    if (request.snapshot !== snapshot) return cancel()
    const stop = watch(readOnline, cancel)
    window.addEventListener("popstate", cancel, true)
    return () => {
      stop()
      window.removeEventListener("popstate", cancel, true)
    }
  }, [request, finish, snapshot])
  useLayoutEffect(() => () => pending.current?.resolve(false), [])

  const dialog = request && <AlertDialog.Backdrop isOpen isKeyboardDismissDisabled={false} onOpenChange={open => { if (!open) finish(false) }}>
    <AlertDialog.Container placement="center">
      <AlertDialog.Dialog aria-describedby={description}>
        <AlertDialog.Header><AlertDialog.Heading>{translate("common.confirmAction")}</AlertDialog.Heading></AlertDialog.Header>
        <AlertDialog.Body><p id={description} className="whitespace-pre-wrap wrap-anywhere">{request.message}</p></AlertDialog.Body>
        <AlertDialog.Footer>
          <Button type="button" variant="tertiary" autoFocus onPress={() => finish(false)}>{translate("common.cancel")}</Button>
          <Button type="button" onPress={() => finish(true)}>{translate("common.confirm")}</Button>
        </AlertDialog.Footer>
      </AlertDialog.Dialog>
    </AlertDialog.Container>
  </AlertDialog.Backdrop>
  return [confirm, dialog] as const
}
