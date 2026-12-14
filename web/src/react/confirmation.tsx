import { AlertDialog, Button } from "@heroui/react"
import { useCallback, useId, useLayoutEffect, useRef, useState } from "react"
import { translate } from "./i18n"

type Request = { message: string; resolve: (accepted: boolean) => void }

export function useConfirmation() {
  const description = useId()
  const pending = useRef<Request | null>(null)
  const [request, setRequest] = useState<Request | null>(null)
  const confirm = useCallback((message: string) => new Promise<boolean>((resolve) => {
    if (pending.current) return resolve(false)
    pending.current = { message, resolve }
    setRequest(pending.current)
  }), [])

  const finish = useCallback((accepted: boolean) => {
    if (!request || pending.current !== request) return
    pending.current = null
    setRequest(null)
    request.resolve(accepted)
  }, [request])

  useLayoutEffect(() => {
    if (!request) return
    const cancel = () => finish(false)
    window.addEventListener("popstate", cancel, true)
    return () => window.removeEventListener("popstate", cancel, true)
  }, [request, finish])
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
