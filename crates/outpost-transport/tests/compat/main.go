// Independent legacy Go SSH peer. This is a compatibility test fixture, not a shipped service.
package main

import (
    "bytes"
    "crypto/rand"
    "crypto/sha256"
    "encoding/base64"
    "encoding/hex"
    "encoding/json"
    "fmt"
    "io"
    "net"
    "os"
    "time"

    "golang.org/x/crypto/ssh"
)

func must(err error) { if err != nil { panic(err) } }
func key(path string) ssh.Signer {
    data, err := os.ReadFile(path); must(err)
    signer, err := ssh.ParsePrivateKey(data); must(err)
    return signer
}
func main() {
    // mode address relay-or-host-key token echo-port-or-registration-key
    if len(os.Args) != 6 { panic("mode address key token port-or-hostkey") }
    mode, address, expected, token, extra := os.Args[1], os.Args[2], key(os.Args[3]), os.Args[4], os.Args[5]
    user := "outpost"; if mode == "relay" { user = "laptop" }
    config := &ssh.ClientConfig{User:user, Auth:[]ssh.AuthMethod{ssh.Password(token)}, Timeout:5*time.Second,
        HostKeyCallback: func(_ string, _ net.Addr, supplied ssh.PublicKey) error {
            if !bytes.Equal(expected.PublicKey().Marshal(), supplied.Marshal()) { return fmt.Errorf("host key changed") }; return nil
        },
    }
    client, err := ssh.Dial("tcp", address, config); must(err); defer client.Close()
    if mode == "host" {
        channel, err := client.Dial("tcp", "localhost:"+extra); must(err); defer channel.Close()
        _, err = channel.Write([]byte("legacy Go phone")); must(err)
        data := make([]byte,len("legacy Go phone")); _, err = io.ReadFull(channel,data); must(err)
        if string(data) != "legacy Go phone" { panic("forward corruption") }
        if forbidden, err := client.Dial("tcp", "192.0.2.1:80"); err == nil { forbidden.Close(); panic("external forwarding accepted") }
    } else {
        host := key(extra); public := host.PublicKey().Marshal(); digest := sha256.Sum256(public)
        hostID := hex.EncodeToString(digest[:]); pairID := fmt.Sprintf("%064x",42); sealed := base64.StdEncoding.EncodeToString(make([]byte,40))
        proof := append(append([]byte("outpost-register-v1\x00"),client.SessionID()...),[]byte(hostID+"\n"+pairID+"\n"+sealed)...)
        signature, err := host.Sign(rand.Reader,proof); must(err)
        request, err := json.Marshal(map[string]string{"hostId":hostID,"pairId":pairID,"sealed":sealed,"publicKey":base64.StdEncoding.EncodeToString(public),"signature":base64.StdEncoding.EncodeToString(ssh.Marshal(signature))}); must(err)
        ok, _, err := client.SendRequest("outpost-register@v1",true,request); must(err); if !ok { panic("legacy registration rejected") }
        listener, err := client.Listen("tcp","127.0.0.1:0"); must(err); defer listener.Close()
        completion := make(chan error,1)
        go func() { incoming, err := listener.Accept(); if err != nil { completion<-err;return }; defer incoming.Close(); _, err=io.Copy(incoming,incoming);completion<-err }()
        phone, err := net.DialTimeout("tcp",listener.Addr().String(),5*time.Second); must(err)
        must(phone.SetDeadline(time.Now().Add(5*time.Second)))
        _,err=phone.Write([]byte("legacy Go laptop")); must(err)
        data:=make([]byte,len("legacy Go laptop")); _,err=io.ReadFull(phone,data);must(err)
        if string(data)!="legacy Go laptop" { panic("relay forward corruption") }; phone.Close()
        must(<-completion)
        replay,err:=ssh.Dial("tcp",address,config);must(err);defer replay.Close()
        ok,_,err=replay.SendRequest("outpost-register@v1",true,request);must(err);if ok {panic("session replay accepted")}
    }
    fmt.Println("legacy Go " + mode + " compatibility passed")
}
